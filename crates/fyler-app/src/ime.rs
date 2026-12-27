//! The uncommitted IME string is not part of a Neovim buffer. It belongs
//! to the original pane or transient picker session, even across focus changes.
use fyler_core::{PaneId, editor::Mode};
use std::ops::Range;

pub(crate) fn accepts(mode: &Mode) -> bool {
    matches!(mode, Mode::Insert | Mode::Replace | Mode::Cmdline)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Target {
    Pane(PaneId),
    Picker(u64),
    #[cfg(any(test, all(windows, target_env = "msvc")))]
    Help(u64),
    #[cfg(all(windows, target_env = "msvc"))]
    Global(u64),
}
impl From<PaneId> for Target {
    fn from(pane: PaneId) -> Self {
        Self::Pane(pane)
    }
}

#[derive(Default)]
pub(crate) struct Composition {
    owner: Option<Target>,
    pub marked: String,
    pub selection: Range<usize>,
    interrupted: bool,
}

impl Composition {
    pub fn composing(&self) -> bool {
        self.owner.is_some()
    }
    pub fn owns(&self, id: impl Into<Target>) -> bool {
        self.owner == Some(id.into())
    }

    pub fn interrupt(&mut self) {
        if self.composing() {
            self.interrupted = true;
        }
        self.owner = None;
        self.marked.clear();
        self.selection = 0..0;
    }

    pub fn update(&mut self, pane: impl Into<Target>, text: &str, selected: Option<Range<usize>>) {
        let pane = pane.into();
        if text.is_empty() {
            *self = Self::default();
            return;
        }
        if self.owner.is_some_and(|id| id != pane) {
            self.interrupt();
            return;
        }
        if self.interrupted {
            return;
        }
        self.owner = Some(pane);
        self.marked = text.to_owned();
        let end = text.encode_utf16().count();
        let cursor = selected.unwrap_or(end..end);
        self.selection = cursor.start.min(end)..cursor.end.max(cursor.start).min(end);
    }

    pub fn commit(&mut self, pane: impl Into<Target>, text: &str) -> bool {
        let previous = std::mem::take(self);
        if text.is_empty() || text.chars().any(char::is_control) || previous.interrupted {
            return false;
        }
        if let Some(id) = previous.owner {
            return pane.into() == id;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preedit_uses_utf16_and_never_moves_to_the_other_pane() {
        let [a, b] = [1, 2].map(PaneId::new);
        let mut state = Composition::default();
        state.update(a, "日🌸", Some(3..999));
        assert_eq!(state.selection, 3..3);
        assert!(state.owns(a));
        assert!(!state.commit(b, "日🌸"));
        state.update(a, "変換", None);
        state.interrupt();
        state.update(b, "危険", None);
        assert!(!state.commit(b, "変換"));
        state.update(b, "かな", None);
        assert!(state.commit(b, "仮名"));
        assert!(state.marked.is_empty());
    }

    #[test]
    fn search_preedit_is_not_a_pane_or_a_new_picker_on_the_same_pane() {
        let mut state = Composition::default();
        state.update(Target::Picker(1), "資料", Some(2..2));
        assert!(!state.owns(PaneId::new(1)));
        assert!(!state.commit(Target::Picker(2), "資料"));
        state.update(Target::Picker(3), "資料", None);
        assert!(!state.commit(PaneId::new(3), "資料"));
        state.update(Target::Picker(4), "作業🌸", None);
        assert_eq!(state.selection, 4..4);
        assert!(state.commit(Target::Picker(4), "作業🌸"));
    }

    #[test]
    fn help_preedit_cannot_commit_into_a_pane_or_reopened_search() {
        let mut state = Composition::default();
        state.update(Target::Help(1), "操作", Some(2..2));
        assert!(state.owns(Target::Help(1)));
        assert!(!state.commit(Target::Pane(PaneId::new(1)), "操作"));
        state.update(Target::Help(1), "操作", None);
        assert!(!state.commit(Target::Help(2), "操作"));
    }

    #[test]
    fn repeated_direct_input_and_cancellation_are_distinct() {
        let a = PaneId::new(1);
        let mut state = Composition::default();
        assert!(state.commit(a, "あ"));
        assert!(state.commit(a, "あ"));
        state.update(a, "未確定", None);
        assert!(!state.commit(a, ""));
        assert!(!state.composing());
        for mode in [Mode::Normal, Mode::Visual, Mode::OperatorPending] {
            assert!(!accepts(&mode));
        }
        for mode in [Mode::Insert, Mode::Replace, Mode::Cmdline] {
            assert!(accepts(&mode));
        }
    }
}
