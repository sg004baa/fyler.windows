//! GPUI picker state. No path probes run on the render thread.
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
    /// UTF-8 byte offset maintained at a valid character boundary.
    pub cursor: usize,
    last_query: String,
    pub pending: bool,
    pub query_error: Option<String>,
    pub selected: usize,
    selection_explicit: bool,
    retained_selection: Option<PickerTarget>,
    hits: Vec<PickerHit>,
    pub indexing: bool,
    pub retrieving: bool,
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
            cursor: prefix.len(),
            last_query: prefix.to_owned(),
            pending: true,
            query_error: None,
            selected: 0,
            selection_explicit: false,
            retained_selection: None,
            hits: vec![],
            indexing: true,
            retrieving: false,
            history: History::default(),
            provisional_matcher: Matcher::new(Config::DEFAULT.match_paths()),
            recall: None,
        };
        let action = view.request();
        (view, action)
    }
    fn request(&mut self) -> GuiAction {
        self.current = NEXT.fetch_add(1, Ordering::Relaxed);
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
        self.cursor = self.query.len();
        self.hits.clear();
        Some(self.query_replaced())
    }
    fn query_replaced(&mut self) -> GuiAction {
        // `edited` is called after the editor mutates the query. Keep the
        // byte-offset cursor on a valid boundary even when text was removed
        // around it.
        self.cursor = self.cursor.min(self.query.len());
        while !self.query.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
        self.query_error = None;
        self.pending = true;
        self.retrieving = false;
        let old_workspace = workspace_query(&self.last_query).is_some();
        let workspace = workspace_query(&self.query);
        let plain = workspace.unwrap_or(&self.query);
        let provisional = old_workspace == workspace.is_some()
            && !plain.trim().is_empty()
            && plain.len() <= 256
            && !plain.contains(':')
            && self.last_query != self.query;
        if provisional && let Ok(parsed) = Query::parse(plain) {
            let previous = self
                .hits
                .get(self.selected)
                .filter(|_| self.selection_explicit)
                .map(|hit| hit.target.clone());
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
                    let score =
                        parsed.score(&candidate, Utf32String::from(text).slice(..), matcher)?;
                    Some((hit, score))
                })
                .collect();
            if workspace.is_none() {
                ranked.sort_unstable_by(|(a, ar), (b, br)| {
                    br.cmp(ar)
                        .then_with(|| compare_fuzzy_display(&a.display, &b.display))
                });
            }
            self.hits = ranked.into_iter().map(|(hit, _)| hit).collect();
            let position = previous.as_ref().and_then(|old| {
                self.hits
                    .iter()
                    .position(|hit| hit.target == *old && Arc::ptr_eq(&hit.target.root, &old.root))
            });
            self.selection_explicit = position.is_some();
            self.selected = position.unwrap_or(0);
        } else {
            self.selected = 0;
            self.selection_explicit = false;
            self.hits.clear();
        }
        self.retained_selection = None;
        self.last_query.clone_from(&self.query);
        self.request()
    }
    pub fn receive(&mut self, event: GuiEvent) {
        let GuiEvent::PickerResults {
            query_error,
            pane_id,
            request_id,
            query,
            results,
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
        let follow_best = self.pending && !self.selection_explicit;
        self.pending = false;
        self.retrieving = retrieving;
        self.query_error = query_error.map(String::from);
        self.indexing = indexing;
        if self.query.trim().is_empty() {
            self.query_error = None;
            self.hits.clear();
            self.selected = 0;
            self.selection_explicit = false;
            self.retained_selection = None;
            return;
        }
        if self.query_error.is_some() {
            return;
        }
        let previous = if follow_best {
            None
        } else {
            self.hits
                .get(self.selected)
                .map(|hit| hit.target.clone())
                .or_else(|| self.retained_selection.take())
        };
        if let Some(old) = previous {
            self.selected = results
                .iter()
                .position(|hit| hit.target == old && Arc::ptr_eq(&hit.target.root, &old.root))
                .unwrap_or(usize::MAX);
            self.retained_selection = (self.selected == usize::MAX).then_some(old);
        } else {
            self.selected = 0;
            self.retained_selection = None;
        }
        self.hits = results;
    }
    pub fn visible(&self) -> Option<&[PickerHit]> {
        (!self.query.trim().is_empty()
            && self.query_error.is_none()
            && (!self.pending || !self.hits.is_empty()))
        .then_some(self.hits.as_slice())
    }
    pub fn step(&mut self, down: bool) {
        if self.hits.is_empty() {
            return;
        }
        self.retained_selection = None;
        self.selection_explicit = true;
        self.selected = if self.selected >= self.hits.len() {
            0
        } else if down {
            (self.selected + 1).min(self.hits.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(1)
        };
    }
    pub fn choose(&self, index: usize, open: bool) -> Option<GuiAction> {
        if self.pending || self.query.trim().is_empty() || self.query_error.is_some() {
            return None;
        }
        Some(GuiAction::PickerSelect {
            pane_id: self.pane,
            target: self.visible()?.get(index)?.target.clone(),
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
    fn response(action: &GuiAction, name: &str) -> GuiEvent {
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
            indexed_count: 99,
            indexing: false,
            retrieving: false,
        }
    }
    fn empty_response(action: &GuiAction) -> GuiEvent {
        let mut event = response(action, "unused");
        if let GuiEvent::PickerResults { results, .. } = &mut event {
            results.clear();
        }
        event
    }

    #[test]
    fn auto_selection_tracks_ranking_and_explicit_selection_survives_refresh() {
        let (mut view, initial) = View::open(PaneId::new(1), "a");
        let mut event = response(&initial, "a/alpha-long.txt");
        let GuiEvent::PickerResults { results, .. } = &mut event else {
            panic!()
        };
        let mut shorter = results[0].clone();
        shorter.display = "z/alpha.txt".into();
        shorter.target.path = TreePath::parse("z/alpha.txt");
        results.push(shorter);
        view.receive(event);

        view.query = "alpha".into();
        let edited = view.edited();
        assert_eq!(
            view.visible().unwrap()[view.selected].display,
            "z/alpha.txt"
        );
        let mut reranked = response(&edited, "a/alpha-long.txt");
        if let GuiEvent::PickerResults { results, .. } = &mut reranked {
            let mut first = results[0].clone();
            first.display = "z/alpha.txt".into();
            first.target.path = TreePath::parse("z/alpha.txt");
            results.insert(0, first);
        }
        view.receive(reranked);
        assert_eq!(
            view.visible().unwrap()[view.selected].display,
            "z/alpha.txt"
        );

        view.step(true);
        let refresh = view.request();
        let mut updated = response(&refresh, "z/alpha.txt");
        if let GuiEvent::PickerResults { results, .. } = &mut updated {
            let mut other = results[0].clone();
            other.display = "a/alpha-long.txt".into();
            other.target.path = TreePath::parse("a/alpha-long.txt");
            results.push(other);
        }
        view.receive(updated);
        assert_eq!(
            view.visible().unwrap()[view.selected].display,
            "a/alpha-long.txt"
        );
    }

    #[test]
    fn reopening_picker_on_same_pane_has_distinct_session_and_rejects_old_results() {
        let pane = PaneId::new(1);
        let (first, first_request) = View::open(pane, "main");
        let (mut reopened, new_request) = View::open(pane, "main");
        assert_ne!(first.session, reopened.session);
        reopened.receive(response(&first_request, "outdated.rs"));
        assert!(reopened.visible().is_none());
        reopened.receive(response(&new_request, "main.rs"));
        assert_eq!(reopened.visible().unwrap()[0].display, "main.rs");
        assert!(reopened.choose(0, false).is_some());
    }

    #[test]
    fn plain_query_refines_visible_shortlist_without_allowing_stale_actions() {
        let (mut view, initial) = View::open(PaneId::new(1), "m");
        let mut event = response(&initial, "src/main.rs");
        let GuiEvent::PickerResults { results, .. } = &mut event else {
            panic!()
        };
        let mut other = results[0].clone();
        other.display = "src/module.rs".into();
        other.target.path = TreePath::parse("src/module.rs");
        results.push(other);
        view.receive(event);
        assert_eq!(view.visible().unwrap().len(), 2);
        assert!(view.choose(0, false).is_some());

        view.query = "mai".into();
        let request = view.edited();
        assert_eq!(view.visible().unwrap().len(), 1);
        assert_eq!(view.visible().unwrap()[0].display, "src/main.rs");
        assert_eq!(view.selected, 0);
        assert!(view.choose(0, false).is_none());
        view.receive(response(&initial, "outdated.rs"));
        assert_eq!(view.visible().unwrap()[0].display, "src/main.rs");
        assert!(view.choose(0, false).is_none());

        view.receive(response(&request, "src/main.rs"));
        assert!(view.choose(0, false).is_some());
        view.query.clear();
        let clear = view.edited();
        assert!(view.visible().is_none());
        view.receive(empty_response(&clear));
        assert!(view.visible().is_none());
        assert!(view.choose(0, false).is_none());
    }

    #[test]
    fn selected_identity_survives_reranking_and_explicit_queries_wait_for_worker() {
        let (mut view, initial) = View::open(PaneId::new(1), "m");
        let mut event = response(&initial, "main.rs");
        let GuiEvent::PickerResults { results, .. } = &mut event else {
            panic!()
        };
        let mut second = results[0].clone();
        second.display = "src/main.rs".into();
        second.target.path = TreePath::parse("src/main.rs");
        results.push(second);
        view.receive(event);
        view.step(true);
        view.query = "ma".into();
        let req = view.edited();
        assert_eq!(
            view.visible().unwrap()[view.selected].display,
            "src/main.rs"
        );
        assert!(view.choose(view.selected, false).is_none());
        let mut event = response(&req, "src/main.rs");
        let GuiEvent::PickerResults { results, .. } = &mut event else {
            panic!()
        };
        let mut other = results[0].clone();
        other.display = "main.rs".into();
        other.target.path = TreePath::parse("main.rs");
        results.push(other);
        view.receive(event);
        assert_eq!(view.selected, 0);
        assert!(view.choose(view.selected, false).is_some());

        view.query = "kind:file main".into();
        let _ = view.edited();
        assert!(view.visible().is_none());
        assert!(view.choose(0, false).is_none());
    }

    #[test]
    fn first_verified_page_can_be_used_and_preserves_off_page_selection_until_append() {
        let (mut view, initial) = View::open(PaneId::new(1), "m");
        let mut both = response(&initial, "main.rs");
        let GuiEvent::PickerResults { results, .. } = &mut both else {
            panic!()
        };
        let mut second = results[0].clone();
        second.target.path = TreePath::parse("module.rs");
        second.display = "module.rs".into();
        results.push(second);
        view.receive(both);
        view.step(true);
        let refresh = view.request();
        let mut first_page = response(&refresh, "main.rs");
        if let GuiEvent::PickerResults { retrieving, .. } = &mut first_page {
            *retrieving = true;
        }
        view.receive(first_page);
        assert!(view.retrieving);
        assert!(
            view.choose(0, false).is_some(),
            "verified partial rows are usable"
        );
        assert!(
            view.choose(view.selected, false).is_none(),
            "never silently select a different row"
        );
        let mut final_page = response(&refresh, "main.rs");
        if let GuiEvent::PickerResults { results, .. } = &mut final_page {
            let mut second = results[0].clone();
            second.target.path = TreePath::parse("module.rs");
            second.display = "module.rs".into();
            results.push(second);
        }
        view.receive(final_page);
        assert_eq!(view.selected, 1);
        assert!(!view.retrieving);
        assert!(view.choose(view.selected, false).is_some());
    }

    #[test]
    fn invalid_selection_survives_empty_refresh_until_stepping_actual_rows() {
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "removed"));
        view.receive(empty_response(&request));
        view.receive(response(&request, "unrelated"));

        assert!(view.choose(view.selected, true).is_none());
        view.step(true);
        assert!(view.choose(view.selected, true).is_some());
    }

    #[test]
    fn stepping_while_empty_does_not_select_a_future_result() {
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "removed"));
        view.receive(empty_response(&request));
        view.step(true);
        view.receive(response(&request, "new"));

        assert!(view.choose(view.selected, true).is_none());
    }

    #[test]
    fn initial_empty_results_still_autoselect_first_hit() {
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(empty_response(&request));
        view.receive(response(&request, "first"));

        assert!(view.choose(view.selected, true).is_some());
    }

    #[test]
    fn a_new_query_clears_selection_invalidation() {
        let (mut view, request) = View::open(PaneId::new(1), "initial");
        view.receive(response(&request, "removed"));
        view.receive(empty_response(&request));

        view.query = "new".into();
        let new_request = view.edited();
        view.receive(response(&new_request, "new result"));

        assert!(view.choose(view.selected, true).is_some());
    }
    #[test]
    fn invalid_pattern_hides_hits_and_never_retries_as_a_fuzzy_query() {
        let (mut view, initial) = View::open(PaneId::new(1), "initial");
        view.receive(response(&initial, "old"));
        view.query = "re:[".into();
        let action = view.edited();
        let mut error = response(&action, "unintended");
        if let GuiEvent::PickerResults { query_error, .. } = &mut error {
            *query_error = Some("Invalid pattern".into());
        }
        view.receive(error);
        assert_eq!(view.query_error.as_deref(), Some("Invalid pattern"));
        assert!(view.choose(0, true).is_none());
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
        view.receive(response(&start, "stale shown"));
        assert_eq!(view.visible().unwrap().len(), 1);
        let recalled = view.recall(true).unwrap();
        assert_eq!(view.query, "query 27");
        assert!(view.choose(0, false).is_none());
        assert_eq!(view.cursor, view.query.len());
        let _ = view.recall(false).unwrap();
        assert_eq!(view.query, "workspace: ");
        assert_eq!(view.cursor, view.query.len());
        view.receive(response(&recalled, "wrong query"));
        assert!(view.visible().is_none());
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
}
