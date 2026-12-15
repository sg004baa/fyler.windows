//! GPUI picker state. A result has a limited lifetime even if a filesystem
//! watcher misses the next ACL change. No path probes run on the render thread.
use super::*;
use fyler_gui::app::{GuiAction, PickerAction};
static NEXT: AtomicU64 = AtomicU64::new(1);

pub(crate) struct View {
    pub pane: PaneId,
    pub session: u64,
    current: u64,
    pub query: String,
    pub query_error: Option<String>,
    pub selected: usize,
    hits: Vec<PickerHit>,
    pub indexing: bool,
    until: Option<Instant>,
    refresh: Option<Instant>,
}
impl View {
    pub fn open(pane: PaneId, prefix: &str) -> (Self, GuiAction) {
        let mut view = Self {
            pane,
            session: NEXT.fetch_add(1, Ordering::Relaxed),
            current: 0,
            query: prefix.to_owned(),
            query_error: None,
            selected: 0,
            hits: vec![],
            indexing: true,
            until: None,
            refresh: None,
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
        self.selected = 0;
        self.query_error = None;
        self.hits.clear();
        self.until = None;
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
            ..
        } = event
        else {
            return;
        };
        if pane_id != self.pane || request_id != self.current || query != self.query {
            return;
        }
        self.query_error = query_error.map(String::from);
        if self.query_error.is_some() {
            self.hits.clear();
            self.until = None;
            self.refresh = None;
            self.indexing = false;
            return;
        }
        self.until = fresh_until.filter(|&t| t > now);
        self.indexing = indexing;
        if let Some(deadline) = self.until {
            self.refresh = Some(deadline - Duration::from_millis(600));
            if let Some(old) = self.hits.get(self.selected) {
                // A changed path at the same index is not the selected object.
                self.selected = results
                    .iter()
                    .position(|hit| hit.target == old.target)
                    .unwrap_or(results.len());
            } else if !self.hits.is_empty() {
                self.selected = results.len();
            }
            self.hits = results;
        } else {
            if !self.hits.is_empty() {
                self.selected = usize::MAX;
            }
            self.hits.clear();
            self.refresh = Some(now + Duration::from_secs(2));
        }
    }
    pub fn tick(&mut self, now: Instant) -> (bool, Option<GuiAction>) {
        let expire = self.until.is_some_and(|t| now >= t);
        if expire {
            self.until = None;
            if !self.hits.is_empty() {
                self.selected = usize::MAX;
            }
            self.hits.clear();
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
            .filter(|&deadline| deadline > now)
            .map(|_| self.hits.as_slice())
    }
    pub fn step(&mut self, down: bool) {
        self.selected = if self.selected >= self.hits.len() {
            0
        } else if down {
            (self.selected + 1).min(self.hits.len().saturating_sub(1))
        } else {
            self.selected.saturating_sub(1)
        };
    }
    pub fn choose(&self, index: usize, open: bool, now: Instant) -> Option<GuiAction> {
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
        let target = PickerTarget {
            root: Arc::from(Path::new("root")),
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
        }
    }
    #[test]
    fn invalid_pattern_hides_hits_and_never_retries_as_a_fuzzy_query() {
        let now = Instant::now();
        let (mut view, initial) = View::open(PaneId::new(1), "");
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
    fn first_request_uses_the_visible_scope_and_can_be_cleared() {
        let (mut view, first) = View::open(PaneId::new(1), "in:. ");
        assert!(
            matches!(first,GuiAction::PickerQuery{query,..} if query == view.query && query=="in:. ")
        );
        view.query.clear();
        assert!(matches!(view.edited(),GuiAction::PickerQuery{query,..} if query.is_empty()));
    }
    #[test]
    fn reopen_refresh_and_slow_checks_never_expose_a_previous_query() {
        let now = Instant::now();
        let pane = PaneId::new(8);
        let (_, old) = View::open(pane, "");
        let (mut view, current) = View::open(pane, "");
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
