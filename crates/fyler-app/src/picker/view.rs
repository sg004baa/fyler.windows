//! GPUI picker state. A result has a limited lifetime even if a filesystem
//! watcher misses the next ACL change. No path probes run on the render thread.
use super::*;
use fyler_gui::app::{GuiAction, PickerAction};
static NEXT: AtomicU64 = AtomicU64::new(1);

/// Kept only in the owning window, with neither result rows nor disk I/O.
const RECENT: usize = 20;
#[derive(Clone, Default)]
pub(crate) struct History(Vec<String>);
impl History {
    pub fn record(&mut self, query: &str) {
        if query.trim().is_empty() || query.len() > 2048 {
            return;
        }
        self.0.retain(|old| old != query);
        self.0.insert(0, query.to_owned());
        self.0.truncate(RECENT);
    }
}

pub(crate) struct View {
    pub pane: PaneId,
    pub session: u64,
    current: u64,
    pub query: String,
    last_query: String,
    /// Previous query's authorized names may be re-ranked provisionally,
    /// but cannot be acted on until the new request completes.
    pub pending: bool,
    pub query_error: Option<String>,
    pub selected: usize,
    hits: Vec<PickerHit>,
    pub indexing: bool,
    pub retrieving: bool,
    until: Option<Instant>,
    refresh: Option<Instant>,
    expired_selection: Option<PickerTarget>,
    history: History,
    provisional_matcher: Matcher,
    recall: Option<(usize, String)>,
}
impl View {
    pub fn open(pane: PaneId, prefix: &str) -> (Self, GuiAction) {
        let mut view = Self {
            pane,
            session: NEXT.fetch_add(1, Ordering::Relaxed),
            current: 0,
            query: prefix.to_owned(),
            last_query: prefix.to_owned(),
            pending: true,
            query_error: None,
            selected: 0,
            hits: vec![],
            indexing: true,
            retrieving: false,
            until: None,
            refresh: None,
            expired_selection: None,
            history: History::default(),
            provisional_matcher: Matcher::new(Config::DEFAULT.match_paths()),
            recall: None,
        };
        let action = view.request();
        (view, action)
    }
    fn request(&mut self) -> GuiAction {
        self.current = NEXT.fetch_add(1, Ordering::Relaxed);
        self.refresh = None;
        GuiAction::PickerQuery {
            pane_id: self.pane,
            request_id: self.current,
            query: self.query.clone(),
        }
    }
    pub fn edited(&mut self) -> GuiAction {
        self.recall = None;
        self.query_replaced()
    }
    pub fn set_history(&mut self, previous: History) {
        self.history = previous;
    }
    pub fn recall(&mut self, older: bool) -> Option<GuiAction> {
        if older {
            let next = self.recall.as_ref().map_or(0, |(i, _)| i + 1);
            let query = self.history.0.get(next)?.clone();
            let draft = self
                .recall
                .take()
                .map_or_else(|| self.query.clone(), |(_, draft)| draft);
            self.recall = Some((next, draft));
            self.query = query;
        } else {
            let (index, draft) = self.recall.take()?;
            if index == 0 {
                self.query = draft;
            } else {
                let next = index - 1;
                self.query = self.history.0[next].clone();
                self.recall = Some((next, draft));
            }
        }
        // A history recall is not a refinement of the current shortlist.
        self.hits.clear();
        self.until = None;
        Some(self.query_replaced())
    }
    fn query_replaced(&mut self) -> GuiAction {
        let now = Instant::now();
        self.query_error = None;
        self.pending = true;
        self.retrieving = false;
        self.expired_selection = None;
        let old_workspace = workspace_query(&self.last_query).is_some();
        let workspace = workspace_query(&self.query);
        let plain = workspace.unwrap_or(&self.query);
        // Only simple name/path patterns can be evaluated without metadata or
        // an access check. Keep only still-leased, matching rows during the
        // worker handoff; modified scopes, attributes and malformed patterns
        // must wait for the worker instead of exposing unrelated names.
        let provisional = self.until.is_some_and(|deadline| deadline > now)
            && old_workspace == workspace.is_some()
            && !plain.trim().is_empty()
            && plain.len() <= 256
            && !plain.contains(':')
            && self.last_query != self.query;
        if provisional && let Ok(parsed) = Query::parse(plain) {
            let previous = self.hits.get(self.selected).map(|h| h.target.clone());
            let matcher = &mut self.provisional_matcher;
            let mut ranked: Vec<_> = self
                .hits
                .drain(..)
                .filter_map(|hit| {
                    let candidate =
                        SearchCandidate::new(hit.target.path.to_string(), hit.target.kind, false);
                    let text = if parsed.path {
                        candidate.display.as_ref()
                    } else {
                        hit.target.path.name().unwrap_or("")
                    };
                    let haystack = Utf32String::from(text);
                    let score = parsed.score(&candidate, haystack.slice(..), matcher)?;
                    Some((hit, score))
                })
                .collect();
            // Workspace results are interleaved per root by the worker.
            // During refinement keep their relative order rather than
            // imposing an unrelated cross-root score ordering.
            if workspace.is_none() {
                ranked
                    .sort_by(|(a, ar), (b, br)| br.cmp(ar).then_with(|| a.display.cmp(&b.display)));
            }
            self.hits = ranked.into_iter().map(|(hit, _)| hit).collect();
            self.selected = self
                .hits
                .iter()
                .position(|hit| {
                    previous.as_ref().is_some_and(|old| {
                        hit.target == *old && Arc::ptr_eq(&hit.target.root, &old.root)
                    })
                })
                .unwrap_or(usize::MAX);
        } else {
            self.selected = 0;
            self.hits.clear();
            self.until = None;
        }
        self.last_query.clone_from(&self.query);
        self.request()
    }
    pub fn receive(&mut self, event: GuiEvent, now: Instant) {
        let GuiEvent::PickerResults {
            query_error,
            pane_id,
            request_id,
            query,
            results,
            fresh_until,
            indexing,
            retrieving,
            ..
        } = event
        else {
            return;
        };
        if pane_id != self.pane || request_id != self.current || query != self.query {
            return;
        }
        let was_pending = std::mem::replace(&mut self.pending, false);
        self.retrieving = retrieving;
        self.query_error = query_error.map(String::from);
        if self.query.trim().is_empty() {
            self.query_error = None;
            self.hits.clear();
            self.until = None;
            self.refresh = None;
            self.indexing = indexing;
            return;
        }
        if self.query_error.is_some() {
            self.expire_hits();
            self.expired_selection = None;
            self.until = None;
            // A live catalog may temporarily lose access while a removable
            // or remote root is being restored. Keep the explicit error
            // visible and retry; syntax errors never retry unchanged.
            self.refresh = indexing.then(|| now + Duration::from_secs(2));
            self.indexing = indexing;
            return;
        }
        self.until = fresh_until.filter(|&t| t > now);
        self.indexing = indexing;
        if let Some(deadline) = self.until {
            // Start renewal halfway through the remaining lease. A 600 ms
            // margin was too short for full Windows ACL/identity revalidation
            // on large or deep trees, forcing periodic blank frames.
            self.refresh = Some(now + deadline.duration_since(now) / 2);
            let expired = self.expired_selection.take();
            if let Some(old) = self
                .hits
                .get(self.selected)
                .map(|hit| hit.target.clone())
                .or(expired)
            {
                self.selected = results
                    .iter()
                    .position(|hit| hit.target == old && Arc::ptr_eq(&hit.target.root, &old.root))
                    .unwrap_or(usize::MAX);
                // A good selected row may be outside the first verified page.
                // Remember its identity (never its proof) until the rest of
                // this request arrives. Do not select an unrelated row.
                if self.selected == usize::MAX && retrieving {
                    self.expired_selection = Some(old);
                }
            } else if was_pending {
                self.selected = 0;
            }
            self.hits = results;
        } else {
            self.expire_hits();
            self.refresh = Some(now + Duration::from_secs(2));
        }
    }
    fn expire_hits(&mut self) {
        // Preserve only the selection key internally, not any expired row.
        // A renewed identical target can regain selection; an unrelated
        // result still needs an explicit selection step.
        if !self.hits.is_empty() {
            self.expired_selection = self.hits.get(self.selected).map(|hit| hit.target.clone());
            self.selected = usize::MAX;
        }
        self.hits.clear();
    }
    pub fn tick(&mut self, now: Instant) -> (bool, Option<GuiAction>) {
        let expire = self.until.is_some_and(|t| now >= t);
        if expire {
            self.until = None;
            self.expire_hits();
        }
        (
            expire,
            self.refresh
                .is_some_and(|t| now >= t)
                .then(|| self.request()),
        )
    }
    pub fn visible(&self, now: Instant) -> Option<&[PickerHit]> {
        self.until
            .filter(|&deadline| deadline > now && !self.query.trim().is_empty())
            .map(|_| self.hits.as_slice())
    }
    pub fn step(&mut self, down: bool) {
        if self.hits.is_empty() {
            return;
        }
        self.expired_selection = None;
        self.selected = if self.selected >= self.hits.len() {
            0
        } else if down {
            (self.selected + 1).min(self.hits.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(1)
        };
    }
    pub fn choose(&self, index: usize, open: bool, now: Instant) -> Option<GuiAction> {
        if self.pending || self.query.trim().is_empty() {
            return None;
        }
        Some(GuiAction::PickerSelect {
            pane_id: self.pane,
            target: self.visible(now)?.get(index)?.target.clone(),
            action: if open {
                PickerAction::Open
            } else {
                PickerAction::Jump
            },
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn response(action: &GuiAction, name: &str, now: Instant) -> GuiEvent {
        let GuiAction::PickerQuery {
            pane_id,
            request_id,
            query,
        } = action
        else {
            panic!()
        };
        static ROOT: OnceLock<Arc<Path>> = OnceLock::new();
        let target = PickerTarget {
            root: ROOT.get_or_init(|| Arc::from(Path::new("root"))).clone(),
            path: TreePath::parse(name),
            kind: EntryKind::File,
            identity: FileIdentity { volume: 1, file: 2 },
        };
        GuiEvent::PickerResults {
            query_error: None,
            pane_id: *pane_id,
            request_id: *request_id,
            query: query.clone(),
            results: vec![PickerHit {
                display: name.into(),
                target,
            }],
            fresh_until: Some(now + Duration::from_secs(3)),
            indexed_count: 99,
            indexing: false,
            retrieving: false,
        }
    }
    fn empty_response(action: &GuiAction, now: Instant) -> GuiEvent {
        let mut event = response(action, "unused", now);
        if let GuiEvent::PickerResults { results, .. } = &mut event {
            results.clear();
        }
        event
    }

    #[test]
    fn plain_query_refines_visible_shortlist_without_allowing_stale_actions() {
        let now = Instant::now();
        let (mut view, initial) = View::open(PaneId::new(1), "m");
        let mut event = response(&initial, "src/main.rs", now);
        let GuiEvent::PickerResults { results, .. } = &mut event else {
            panic!()
        };
        let mut other = results[0].clone();
        other.display = "src/module.rs".into();
        other.target.path = TreePath::parse("src/module.rs");
        results.push(other);
        view.receive(event, now);
        assert_eq!(view.visible(now).unwrap().len(), 2);
        assert!(view.choose(0, false, now).is_some());

        view.query = "mai".into();
        let request = view.edited();
        assert_eq!(view.visible(now).unwrap().len(), 1);
        assert_eq!(view.visible(now).unwrap()[0].display, "src/main.rs");
        assert_eq!(view.selected, 0);
        assert!(view.choose(0, false, now).is_none());
        view.receive(response(&initial, "outdated.rs", now), now);
        assert_eq!(view.visible(now).unwrap()[0].display, "src/main.rs");
        assert!(view.choose(0, false, now).is_none());

        view.receive(response(&request, "src/main.rs", now), now);
        assert!(view.choose(0, false, now).is_some());
        view.query = "src/main".into();
        let request = view.edited();
        assert_eq!(view.visible(now).unwrap()[0].display, "src/main.rs");
        assert!(view.choose(0, false, now).is_none());
        let expired = now + Duration::from_secs(3);
        assert!(view.visible(expired).is_none());
        assert!(view.choose(0, false, expired).is_none());
        view.receive(response(&request, "src/main.rs", expired), expired);
        assert!(view.choose(0, false, expired).is_some());

        view.query.clear();
        let clear = view.edited();
        assert!(view.visible(expired).is_none());
        view.receive(empty_response(&clear, expired), expired);
        assert!(view.visible(expired).is_none());
        assert!(view.choose(0, false, expired).is_none());
    }

    #[test]
    fn selected_identity_survives_reranking_and_explicit_queries_wait_for_worker() {
        let now = Instant::now();
        let (mut view, initial) = View::open(PaneId::new(1), "m");
        let mut event = response(&initial, "main.rs", now);
        let GuiEvent::PickerResults { results, .. } = &mut event else {
            panic!()
        };
        let mut second = results[0].clone();
        second.display = "src/main.rs".into();
        second.target.path = TreePath::parse("src/main.rs");
        results.push(second);
        view.receive(event, now);
        view.step(true);
        view.query = "ma".into();
        let req = view.edited();
        assert_eq!(
            view.visible(now).unwrap()[view.selected].display,
            "src/main.rs"
        );
        assert!(view.choose(view.selected, false, now).is_none());
        let mut event = response(&req, "src/main.rs", now);
        let GuiEvent::PickerResults { results, .. } = &mut event else {
            panic!()
        };
        let mut other = results[0].clone();
        other.display = "main.rs".into();
        other.target.path = TreePath::parse("main.rs");
        results.push(other);
        view.receive(event, now);
        assert_eq!(view.selected, 0);
        assert!(view.choose(view.selected, false, now).is_some());

        view.query = "kind:file main".into();
        let _ = view.edited();
        assert!(view.visible(now).is_none());
        assert!(view.choose(0, false, now).is_none());
    }

    #[test]
    fn first_verified_page_can_be_used_and_preserves_off_page_selection_until_append() {
        let now = Instant::now();
        let (mut view, initial) = View::open(PaneId::new(1), "m");
        let mut both = response(&initial, "main.rs", now);
        let GuiEvent::PickerResults { results, .. } = &mut both else {
            panic!()
        };
        let mut second = results[0].clone();
        second.target.path = TreePath::parse("module.rs");
        second.display = "module.rs".into();
        results.push(second);
        view.receive(both, now);
        view.step(true);
        let refresh = view.request();
        let mut first_page = response(&refresh, "main.rs", now);
        if let GuiEvent::PickerResults { retrieving, .. } = &mut first_page {
            *retrieving = true;
        }
        view.receive(first_page, now);
        assert!(view.retrieving);
        assert!(
            view.choose(0, false, now).is_some(),
            "verified partial rows are usable"
        );
        assert!(
            view.choose(view.selected, false, now).is_none(),
            "never silently select a different row"
        );
        let mut final_page = response(&refresh, "main.rs", now);
        if let GuiEvent::PickerResults { results, .. } = &mut final_page {
            let mut second = results[0].clone();
            second.target.path = TreePath::parse("module.rs");
            second.display = "module.rs".into();
            results.push(second);
        }
        view.receive(final_page, now);
        assert_eq!(view.selected, 1);
        assert!(!view.retrieving);
        assert!(view.choose(view.selected, false, now).is_some());
    }

    #[test]
    fn invalid_selection_survives_empty_refresh_until_stepping_actual_rows() {
        let now = Instant::now();
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "removed", now), now);
        view.receive(empty_response(&request, now), now);
        view.receive(response(&request, "unrelated", now), now);

        assert!(view.choose(view.selected, true, now).is_none());
        view.step(true);
        assert!(view.choose(view.selected, true, now).is_some());
    }

    #[test]
    fn stepping_while_empty_does_not_select_a_future_result() {
        let now = Instant::now();
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "removed", now), now);
        view.receive(empty_response(&request, now), now);
        view.step(true);
        view.receive(response(&request, "new", now), now);

        assert!(view.choose(view.selected, true, now).is_none());
    }

    #[test]
    fn initial_empty_results_still_autoselect_first_hit() {
        let now = Instant::now();
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(empty_response(&request, now), now);
        view.receive(response(&request, "first", now), now);

        assert!(view.choose(view.selected, true, now).is_some());
    }

    #[test]
    fn a_new_query_clears_selection_invalidation() {
        let now = Instant::now();
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "removed", now), now);
        view.receive(empty_response(&request, now), now);

        view.query = "new".into();
        let new_request = view.edited();
        view.receive(response(&new_request, "new result", now), now);

        assert!(view.choose(view.selected, true, now).is_some());
    }
    #[test]
    fn invalid_pattern_hides_hits_and_never_retries_as_a_fuzzy_query() {
        let now = Instant::now();
        let (mut view, initial) = View::open(PaneId::new(1), "initial");
        view.receive(response(&initial, "old", now), now);
        view.query = "re:[".into();
        let action = view.edited();
        let mut error = response(&action, "unintended", now);
        if let GuiEvent::PickerResults { query_error, .. } = &mut error {
            *query_error = Some("Invalid pattern".into());
        }
        view.receive(error, now);
        assert_eq!(view.query_error.as_deref(), Some("Invalid pattern"));
        assert!(view.choose(0, true, now).is_none());
        assert!(view.tick(now + Duration::from_secs(4)).1.is_none());
        let _ = view.edited();
        assert_eq!(view.query_error, None);
    }
    #[test]
    fn recalling_history_restores_draft_and_never_reuses_previous_result_rows() {
        let mut history = History::default();
        for i in 0..30 {
            history.record(&format!("query {i}"))
        }
        history.record("query 27");
        assert_eq!(history.0.len(), 20);
        assert_eq!(history.0[0], "query 27");
        let (mut view, start) = View::open(PaneId::new(1), "workspace: ");
        view.set_history(history);
        let now = Instant::now();
        view.receive(response(&start, "stale shown", now), now);
        assert_eq!(view.visible(now).unwrap().len(), 1);
        let recalled = view.recall(true).unwrap();
        assert_eq!(view.query, "query 27");
        assert!(view.choose(0, false, now).is_none());
        view.receive(response(&start, "stale delayed", now), now);
        assert!(view.visible(now).is_none());
        view.recall(true).unwrap();
        assert_eq!(view.query, "query 29");
        view.recall(false).unwrap();
        assert_eq!(view.query, "query 27");
        view.recall(false).unwrap();
        assert_eq!(view.query, "workspace: ");
        assert!(view.recall(false).is_none());
        view.receive(response(&recalled, "wrong query", now), now);
        assert!(view.visible(now).is_none());
    }

    #[test]
    fn first_request_uses_the_visible_scope_and_can_be_cleared() {
        let (mut view, first) = View::open(PaneId::new(1), "in:. ");
        assert!(
            matches!(first,GuiAction::PickerQuery{query,..} if query == view.query && query=="in:. ")
        );
        view.query.clear();
        assert!(matches!(view.edited(),GuiAction::PickerQuery{query,..} if query.is_empty()));
    }
    #[test]
    fn unavailable_catalog_reports_error_and_retries_without_keeping_rows() {
        let now = Instant::now();
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "live", now), now);
        let mut unavailable = empty_response(&request, now);
        if let GuiEvent::PickerResults {
            query_error,
            indexing,
            fresh_until,
            ..
        } = &mut unavailable
        {
            *query_error = Some("Search unavailable".into());
            *indexing = true;
            *fresh_until = None;
        }
        view.receive(unavailable, now);
        assert_eq!(view.query_error.as_deref(), Some("Search unavailable"));
        assert!(view.visible(now).is_none());
        assert!(view.choose(0, false, now).is_none());
        let retry = view.tick(now + Duration::from_secs(2)).1.unwrap();
        view.receive(
            response(&retry, "live", now + Duration::from_secs(2)),
            now + Duration::from_secs(2),
        );
        assert!(view.query_error.is_none());
        assert!(
            view.choose(view.selected, false, now + Duration::from_secs(2))
                .is_none()
        );
    }

    #[test]
    fn renewal_starts_at_half_lease_and_preserves_selection_without_showing_expired_rows() {
        let now = Instant::now();
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "live", now), now);
        assert!(view.tick(now + Duration::from_millis(1499)).1.is_none());
        let deadline = now + Duration::from_secs(3);
        let (expired, refresh) = view.tick(now + Duration::from_millis(1500));
        assert!(!expired);
        let refresh = refresh.unwrap();
        assert!(
            view.choose(0, false, now + Duration::from_millis(2900))
                .is_some()
        );
        assert!(view.tick(deadline).0);
        assert!(view.visible(deadline).is_none());
        assert!(view.choose(0, false, deadline).is_none());
        view.receive(response(&refresh, "live", deadline), deadline);
        assert_eq!(view.selected, 0);
        assert!(view.choose(0, false, deadline).is_some());
        let refresh = view.tick(deadline + Duration::from_millis(1500)).1.unwrap();
        let deadline = deadline + Duration::from_secs(3);
        view.tick(deadline);
        let mut replacement = response(&refresh, "live", deadline);
        if let GuiEvent::PickerResults { results, .. } = &mut replacement {
            results[0].target.root = Arc::from(Path::new("root"));
        }
        view.receive(replacement, deadline);
        assert!(view.choose(view.selected, false, deadline).is_none());
    }

    #[test]
    fn reopen_refresh_and_slow_checks_never_expose_a_previous_query() {
        let now = Instant::now();
        let pane = PaneId::new(8);
        let (_, old) = View::open(pane, "initial");
        let (mut view, current) = View::open(pane, "initial");
        assert!(view.session > 0);
        view.receive(response(&old, "stale", now), now);
        assert!(view.visible(now).is_none());
        view.receive(response(&current, "live", now), now);
        assert_eq!(view.visible(now).unwrap().len(), 1);
        assert!(!view.indexing);
        view.step(true);
        assert!(view.choose(0, false, now).is_some());
        let (_, refresh) = view.tick(now + Duration::from_millis(2500));
        let refresh = refresh.unwrap();
        let expired = now + Duration::from_secs(3);
        assert!(view.visible(expired).is_none());
        assert!(view.choose(0, true, expired).is_none());
        assert!(view.tick(expired).0);
        view.receive(response(&refresh, "delayed", now), expired);
        assert!(view.visible(expired).is_none());
        view.query = "new".into();
        let action = view.edited();
        view.receive(response(&refresh, "previous", expired), expired);
        assert!(view.visible(expired).is_none());
        view.receive(response(&action, "new", expired), expired);
        assert_eq!(view.visible(expired).unwrap()[0].display, "new");
        view.receive(response(&action, "different", expired), expired);
        assert!(view.choose(view.selected, false, expired).is_none());
    }
}
