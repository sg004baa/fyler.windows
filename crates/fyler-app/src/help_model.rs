//! Help presentation model and search state. Never writes to the pane or finder query.
use crate::design_tokens::geometry;
use fyler_core::keymap::{EditorAction, HelpEntry, HelpSection};

const QUERY_LIMIT: usize = 512;

pub(crate) const PANEL_MARGIN: f32 = geometry::HELP_MARGIN;

pub(crate) fn panel_height(viewport_height: f32) -> f32 {
    (viewport_height - crate::titlebar_layout::HEIGHT - 2. * PANEL_MARGIN)
        .clamp(0., geometry::HELP_MAX_HEIGHT)
}

/// Merge the native shortcuts with the actual, resolved keymap. Alternate
/// ways to invoke the same action share one row; context-dependent keys stay
/// in their own sections.
pub(crate) fn native_entries(mut entries: Vec<HelpEntry>) -> Vec<HelpEntry> {
    use EditorAction as A;
    use HelpSection as S;

    // This Ex command is also emitted by the shared (legacy) GUI options.
    // Keep it visible, but merge it with the configured Refresh action.
    entries.retain(|entry| entry.command != ":refresh" || entry.section != S::Files);
    for (action, alias) in [
        (A::Refresh, ":refresh"),
        (A::TabNext, "Ctrl+Tab"),
        (A::TabPrevious, "Ctrl+Shift+Tab"),
        (A::TabClose, "Ctrl+W"),
        (A::PaneSplitHorizontal, ":FylerPaneSplit"),
        (A::PaneSplitVertical, ":FylerPaneVSplit"),
        (A::PaneClose, ":FylerPaneClose"),
        (A::PaneFocusNext, ":FylerPaneNext"),
        (A::PaneFocusPrevious, ":FylerPanePrevious"),
        (A::PaneFocusLeft, ":FylerPaneLeft"),
        (A::PaneFocusRight, ":FylerPaneRight"),
        (A::PaneFocusUp, ":FylerPaneUp"),
        (A::PaneFocusDown, ":FylerPaneDown"),
    ] {
        let section = action.help_section();
        let description = action.description();
        if let Some(entry) = entries
            .iter_mut()
            .find(|entry| entry.section == section && entry.description == description)
        {
            // Host shortcuts use familiar Ctrl notation. A configured map may
            // already spell the same chord with Neovim notation.
            let key_notation = match alias {
                "Ctrl+Tab" => "<C-Tab>",
                "Ctrl+Shift+Tab" => "<C-S-Tab>",
                "Ctrl+W" => "<C-w>",
                _ => alias,
            };
            if !entry
                .command
                .split(" / ")
                .any(|key| key == alias || key == key_notation)
            {
                entry.command.push_str(" / ");
                entry.command.push_str(alias);
            }
        } else {
            entries.push(HelpEntry {
                section,
                command: alias.into(),
                description: description.into(),
            });
        }
    }

    for (section, command, description) in [
        (S::Preview, "j / k", "Next / previous file"),
        (S::Preview, "Arrows / +/- / r", "Pan / zoom / rotate"),
        (S::Preview, "n / p / # Enter", "PDF next / previous / jump"),
        (
            S::Find,
            "Enter / Ctrl+Enter",
            "Reveal / directly open match",
        ),
        (S::Find, "Ctrl+P / Ctrl+N", "Previous / next search"),
        (S::Index, "Ctrl+Shift+F", "Open filename index"),
        (
            S::Index,
            "Enter / double-click",
            "Navigate to selected path",
        ),
        (S::Index, "F5", "Refresh filename-index search"),
        (S::Index, "Ctrl+H", "Clear filename-index history"),
        (
            S::Application,
            "Feedback: Tab / Ctrl+Enter",
            "Change type / send",
        ),
        (
            S::Application,
            "Recycle Bin: ? / F1",
            "Recycle Bin shortcuts",
        ),
    ] {
        entries.push(HelpEntry {
            section,
            command: command.into(),
            description: description.into(),
        });
    }
    entries
}

/// Preserve the order of the categories and entries, and skip empty groups
/// when filtering, so a search never leaves orphan headings.
pub(crate) fn matching_sections<'a>(
    entries: &'a [HelpEntry],
    query: &str,
) -> Vec<(HelpSection, Vec<&'a HelpEntry>)> {
    let needle = query.to_lowercase();
    HelpSection::ALL
        .into_iter()
        .filter_map(|section| {
            let rows: Vec<_> = entries
                .iter()
                .filter(|entry| entry.section == section && Search::matches(entry, &needle))
                .collect();
            (!rows.is_empty()).then_some((section, rows))
        })
        .collect()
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
                || entry.section.title().to_lowercase().contains(term)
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
    fn native_help_groups_aliases_and_keeps_contextual_shortcuts_distinct() {
        let entry = |action: EditorAction, command: &str| HelpEntry {
            section: action.help_section(),
            command: command.into(),
            description: action.description().into(),
        };
        let entries = native_entries(vec![
            entry(EditorAction::FilePicker, ",f"),
            entry(EditorAction::TabNext, "gt / <C-Tab>"),
            entry(EditorAction::TabPrevious, "gT"),
            entry(EditorAction::PaneClose, "x"),
            entry(EditorAction::Refresh, "<C-r>"),
            HelpEntry {
                section: HelpSection::Find,
                command: "workspace:".into(),
                description: "Search open pane roots".into(),
            },
            HelpEntry {
                section: HelpSection::Files,
                command: ":refresh".into(),
                description: "Refresh the file list".into(),
            },
        ]);
        let action_row = |action: EditorAction| {
            let rows: Vec<_> = entries
                .iter()
                .filter(|entry| entry.description == action.description())
                .collect();
            assert_eq!(rows.len(), 1);
            rows[0].command.as_str()
        };
        assert_eq!(action_row(EditorAction::FilePicker), ",f");
        assert_eq!(action_row(EditorAction::TabNext), "gt / <C-Tab>");
        assert_eq!(action_row(EditorAction::TabPrevious), "gT / Ctrl+Shift+Tab");
        assert_eq!(action_row(EditorAction::PaneClose), "x / :FylerPaneClose");
        assert_eq!(action_row(EditorAction::Refresh), "<C-r> / :refresh");
        assert_eq!(
            entries.iter().filter(|e| e.command == "workspace:").count(),
            1
        );

        let index = matching_sections(&entries, "INDEX");
        assert_eq!(index.len(), 1);
        assert_eq!(index[0].0, HelpSection::Index);
        assert!(
            index[0]
                .1
                .iter()
                .any(|entry| entry.command == "Ctrl+Shift+F")
        );
        assert!(
            index[0]
                .1
                .iter()
                .any(|entry| entry.command == "F5" && entry.description.contains("Refresh"))
        );
        assert!(
            index[0]
                .1
                .iter()
                .any(|entry| entry.command == "Enter / double-click")
        );
        assert!(
            index[0]
                .1
                .iter()
                .any(|entry| entry.command == "Ctrl+H" && entry.description.contains("history"))
        );
        assert!(matching_sections(&entries, "no such shortcut").is_empty());

        let all = matching_sections(&entries, "");
        assert_eq!(
            all.iter().map(|(_, rows)| rows.len()).sum::<usize>(),
            entries.len()
        );
        assert_eq!(all[0].0, HelpSection::Files);
        assert!(all.iter().all(|(_, rows)| !rows.is_empty()));
    }

    #[test]
    fn matches_terms_across_key_and_description() {
        let entry = HelpEntry {
            section: HelpSection::Tabs,
            command: "Ctrl+Tab".into(),
            description: "Next tab".into(),
        };
        assert!(Search::matches(&entry, "ctrl next"));
        assert!(Search::matches(&entry, "panes next"));
        assert!(!Search::matches(&entry, "previous"));
    }
}
