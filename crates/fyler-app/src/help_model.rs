//! State of the Help-only search. Never writes to the pane or finder query.
use crate::design_tokens::geometry;
use fyler_core::keymap::HelpEntry;

const QUERY_LIMIT: usize = 512;

pub(crate) const PANEL_MARGIN: f32 = geometry::HELP_MARGIN;

pub(crate) fn panel_height(viewport_height: f32) -> f32 {
    (viewport_height - crate::titlebar_layout::HEIGHT - 2. * PANEL_MARGIN)
        .clamp(0., geometry::HELP_MAX_HEIGHT)
}

#[derive(Default)]
pub(crate) struct Search {
    committed_filter: String,
    editing: Option<(u64, String)>,
}

impl Search {
    pub(crate) fn session(&self) -> Option<u64> {
        self.editing.as_ref().map(|(id, _)| *id)
    }

    pub(crate) fn start(&mut self, session: u64) {
        if self.editing.is_none() {
            self.editing = Some((session, self.committed_filter.clone()));
        }
    }

    pub(crate) fn finish(&mut self, keep: bool) {
        if let Some((_, query)) = self.editing.take()
            && keep
        {
            self.committed_filter = query;
        }
    }

    pub(crate) fn query(&self) -> &str {
        self.editing
            .as_ref()
            .map_or(self.committed_filter.as_str(), |(_, q)| q.as_str())
    }

    pub(crate) fn append(&mut self, session: u64, text: &str) -> bool {
        let Some((id, query)) = self.editing.as_mut() else {
            return false;
        };
        if *id != session {
            return false;
        }
        let previous = query.len();
        let remaining = QUERY_LIMIT.saturating_sub(query.chars().count());
        query.extend(
            text.chars()
                .map(|c| if c.is_whitespace() { ' ' } else { c })
                .filter(|c| !c.is_control())
                .take(remaining),
        );
        query.len() != previous
    }

    pub(crate) fn backspace(&mut self) -> bool {
        self.editing
            .as_mut()
            .is_some_and(|(_, q)| q.pop().is_some())
    }

    pub(crate) fn clear(&mut self) -> bool {
        self.editing.as_mut().is_some_and(|(_, q)| {
            let changed = !q.is_empty();
            q.clear();
            changed
        })
    }

    pub(crate) fn matches(entry: &HelpEntry, needle: &str) -> bool {
        needle.split_whitespace().all(|term| {
            entry.command.to_lowercase().contains(term)
                || entry.description.to_lowercase().contains(term)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_leaves_room_for_the_caption_and_margins_in_short_windows() {
        assert_eq!(panel_height(861.), 640.);
        assert_eq!(panel_height(240.), 182.);
        assert_eq!(panel_height(58.), 0.);
    }

    #[test]
    fn only_explicit_search_accepts_input_and_stale_sessions_do_not_commit() {
        let mut state = Search::default();
        assert!(!state.append(1, "j"));
        state.start(1);
        assert_eq!(state.session(), Some(1));
        assert!(state.append(1, "jk"));
        assert!(state.append(1, " 読み"));
        assert!(state.backspace());
        assert_eq!(state.query(), "jk 読");
        state.finish(false);
        assert_eq!(state.session(), None);
        assert_eq!(state.query(), "");
        state.start(2);
        assert!(!state.append(1, "old IME commit"));
        assert!(state.append(2, "keyboard\nsearch"));
        state.finish(true);
        assert_eq!(state.query(), "keyboard search");
        state.start(3);
        assert!(state.clear());
        state.finish(false);
        assert_eq!(state.query(), "keyboard search");
    }

    #[test]
    fn matches_terms_across_key_and_description() {
        let entry = HelpEntry {
            command: "Ctrl+Tab".into(),
            description: "Next tab".into(),
        };
        assert!(Search::matches(&entry, "ctrl next"));
        assert!(!Search::matches(&entry, "previous"));
    }
}
