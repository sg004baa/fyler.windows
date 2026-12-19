//! UI-independent presentation and exact ancestor navigation for Index + Trail.
use std::path::{Component, Path, PathBuf};

use fyler_core::{
    EntryId, EntryKind, PaneId, PaneLayout,
    editor::{EditorSnapshot, Mode, TrailTarget},
    grammar::{PrefixParse, split_dir_suffix, split_id_prefix, split_indent},
    tree::BaselineTree,
};

/// A visible tab with split panes has one breadcrumb per leaf; hidden tabs
/// must not affect where the active tab displays its path.
pub(crate) fn breadcrumbs_in_panes(layout: &PaneLayout, active: PaneId) -> bool {
    matches!(layout.visible(active), PaneLayout::Split { .. })
}

/// A displayed breadcrumb is actionable only while its original pane root is
/// still current. Resolve a lexical ancestor, not a string or a filesystem probe.
pub(crate) fn trail_destination<'a>(
    current: &Path,
    displayed: &Path,
    target: &'a Path,
) -> Option<&'a Path> {
    (current == displayed
        && current.is_absolute()
        && !current
            .components()
            .any(|part| part == Component::ParentDir)
        && current
            .ancestors()
            .skip(1)
            .any(|ancestor| ancestor == target))
    .then_some(target)
}

fn direct_child(line: &str) -> Option<(EntryId, &str)> {
    let PrefixParse::WithId { id, rest } = split_id_prefix(line) else {
        return None;
    };
    let (depth, text) = split_indent(rest);
    let (name, directory) = split_dir_suffix(text);
    let mut parts = Path::new(name).components();
    (depth == 0
        && directory
        && matches!(parts.next(), Some(Component::Normal(part)) if part == name)
        && parts.next().is_none())
    .then_some((id, name))
}

pub(crate) fn trail_child_is_current(
    snapshot: &EditorSnapshot,
    line: usize,
    entry: EntryId,
    changedtick: u64,
) -> Option<&str> {
    if snapshot.dirty || snapshot.mode != Mode::Normal || snapshot.changedtick != changedtick {
        return None;
    }
    let (id, name) = direct_child(&snapshot.lines.get(line)?.text)?;
    (id == entry).then_some(name)
}

pub(crate) fn trail_navigation(
    root: &Path,
    shown_root: &Path,
    target: &TrailTarget,
    snapshot: &EditorSnapshot,
    baseline: &BaselineTree,
) -> Option<PathBuf> {
    if root != shown_root
        || !root.is_absolute()
        || snapshot.dirty
        || snapshot.mode != Mode::Normal
        || root.components().any(|part| part == Component::ParentDir)
    {
        return None;
    }
    match target {
        TrailTarget::Ancestor(parent) => {
            trail_destination(root, shown_root, parent).map(Path::to_path_buf)
        }
        &TrailTarget::Child {
            line,
            entry,
            changedtick,
        } => {
            let name = trail_child_is_current(snapshot, line, entry, changedtick)?;
            let known = baseline.get(entry)?;
            (baseline.root == root
                && known.kind == EntryKind::Dir
                && baseline
                    .meta(entry)
                    .is_some_and(|meta| !meta.is_placeholder)
                && known.path.depth() == 1
                && known.path.name() == Some(name))
            .then(|| known.path.to_fs_path(root))
        }
    }
}

#[cfg(any(test, all(windows, target_env = "msvc")))]
pub(crate) mod view {
    use std::{
        ops::Range,
        path::{Path, PathBuf},
    };

    use fyler_core::{
        editor::{CmdlineState, EditorSnapshot, TrailTarget},
        fileinfo::FileInfo,
        keymap::{EditorAction, HelpEntry},
    };

    const MAX_TRAIL_DEPTH: usize = 24;
    const MAX_CHILD_SOURCE_ROWS: usize = 768;
    const MAX_TRAIL_CHILDREN: usize = 16;
    const MIN_TRAIL_WORKSPACE: f32 = 600.;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) enum TrailVisibility {
        #[default]
        Off,
        On,
        Paused,
    }

    #[derive(Default)]
    pub(crate) struct TrailState {
        pub enabled: bool,
    }

    impl TrailState {
        pub(crate) fn toggle(&mut self) {
            self.enabled = !self.enabled;
        }

        pub(crate) fn visibility(&self, workspace_width: f32) -> TrailVisibility {
            if !self.enabled {
                TrailVisibility::Off
            } else if workspace_width >= MIN_TRAIL_WORKSPACE {
                TrailVisibility::On
            } else {
                TrailVisibility::Paused
            }
        }
    }

    pub(crate) struct Trail {
        pub rows: Vec<TrailRow>,
        pub shortened: bool,
    }

    pub(crate) struct TrailRow {
        pub label: String,
        pub path: PathBuf,
        pub indent: usize,
    }

    impl Trail {
        pub(crate) fn for_root(root: &Path) -> Self {
            // Keep the nearest ancestors and the current folder even on an
            // unusually deep path. Every row comes from the session's PathBuf.
            let mut ancestors = root.ancestors();
            let mut rows = ancestors
                .by_ref()
                .take(MAX_TRAIL_DEPTH)
                .map(|path| TrailRow {
                    label: path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    path: path.to_path_buf(),
                    indent: 0,
                })
                .collect::<Vec<_>>();
            let shortened = ancestors.next().is_some();
            rows.reverse();
            for (depth, row) in rows.iter_mut().enumerate() {
                row.indent = depth.min(4);
            }
            Self { rows, shortened }
        }
    }

    pub(crate) struct TrailChildren {
        pub rows: Vec<(String, TrailTarget)>,
        pub shortened: bool,
    }

    impl TrailChildren {
        pub(crate) fn for_listing(
            snapshot: &EditorSnapshot,
            infos: &std::collections::HashMap<fyler_core::EntryId, FileInfo>,
        ) -> Self {
            let mut rows = Vec::new();
            let mut shortened = false;
            if !snapshot.dirty {
                shortened = snapshot.lines.len() > MAX_CHILD_SOURCE_ROWS;
                for (line, value) in snapshot
                    .lines
                    .iter()
                    .take(MAX_CHILD_SOURCE_ROWS)
                    .enumerate()
                {
                    let Some((id, name)) = super::direct_child(&value.text) else {
                        continue;
                    };
                    // The published metadata cache is cleared when this pane
                    // changes root. Don't display a passing old-buffer frame.
                    if !infos.get(&id).is_some_and(|info| !info.is_placeholder) {
                        continue;
                    }
                    if rows.len() == MAX_TRAIL_CHILDREN {
                        shortened = true;
                        break;
                    }
                    rows.push((
                        name.to_owned(),
                        TrailTarget::Child {
                            line,
                            entry: id,
                            changedtick: snapshot.changedtick,
                        },
                    ));
                }
            }
            Self { rows, shortened }
        }
    }

    pub(crate) struct CommandLine {
        pub text: String,
        pub caret: usize,
        pub preedit: Range<usize>,
    }

    impl CommandLine {
        pub(crate) fn from_neovim(state: &CmdlineState, marked: &str) -> Self {
            let mut cursor = state.cursor.min(state.content.len());
            while !state.content.is_char_boundary(cursor) {
                cursor -= 1;
            }
            let mut text = String::with_capacity(state.content.len() + marked.len() + 4);
            text.push(single_line(state.prompt));
            text.extend(state.content[..cursor].chars().map(single_line));
            let caret = text.len();
            text.extend(marked.chars().map(single_line));
            let preedit = caret..text.len();
            text.extend(state.content[cursor..].chars().map(single_line));
            Self {
                text,
                caret,
                preedit,
            }
        }
    }

    // Keep pasted controls visible without sending them back to Neovim or
    // attempting to shape multiple lines in the window-wide command bar.
    fn single_line(ch: char) -> char {
        match ch {
            '\u{0}'..='\u{1f}' => char::from_u32(0x2400 + u32::from(ch)).unwrap_or('�'),
            '\u{7f}' => '␡',
            '\u{85}' | '\u{2028}' | '\u{2029}' => '↵',
            _ => ch,
        }
    }

    pub(crate) fn terminal_hints(entries: &[HelpEntry]) -> String {
        let binding = |description| {
            entries
                .iter()
                .find(|entry| entry.description == description)
                .and_then(|entry| entry.command.split(" / ").next())
                .filter(|binding| !binding.is_empty() && binding.len() <= 22)
        };
        [
            binding(EditorAction::FilePicker.description()).map(|key| format!("{key} Find")),
            entries
                .iter()
                .any(|entry| entry.command == ":w")
                .then_some(":w Review".into()),
            binding(EditorAction::PaneFocusNext.description()).map(|key| format!("{key} Pane")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }
}

#[cfg(test)]
mod tests {
    use super::view::{CommandLine, Trail, terminal_hints};
    use super::*;
    use fyler_core::{
        editor::CmdlineState,
        keymap::{EditorAction, HelpEntry},
    };

    #[test]
    fn trail_targets_are_strict_exact_ancestors_of_the_same_root() {
        let fixture = std::env::temp_dir();
        let parent = fixture.join(" 開発 ");
        let root = parent.join("current");
        let changed = parent.join("other");
        let rows = Trail::for_root(&root).rows;
        assert_eq!(rows.last().unwrap().path, root);
        assert_eq!(rows.last().unwrap().label, "current");
        assert_eq!(rows[rows.len() - 2].label, " 開発 ");
        assert_eq!(
            trail_destination(&root, &root, &parent),
            Some(parent.as_path())
        );
        assert_eq!(trail_destination(&changed, &root, &parent), None);
        assert_eq!(trail_destination(&root, &root, &root), None);
        assert_eq!(trail_destination(&root, &root, &changed), None);
        assert_eq!(trail_destination(&root, &root, Path::new("..")), None);
    }

    #[test]
    fn nested_visible_split_uses_each_panes_path_and_not_the_other_panes_ancestor() {
        use fyler_core::SplitDirection;

        let left = PaneId::new(1);
        let right = PaneId::new(2);
        let below = PaneId::new(3);
        let other_tab = PaneId::new(4);
        let layout = PaneLayout::Leaf(left)
            .split(left, SplitDirection::Vertical, right)
            .unwrap()
            .split(right, SplitDirection::Horizontal, below)
            .unwrap()
            .with_tab(left, other_tab)
            .unwrap();
        for pane in [left, right, below] {
            assert!(breadcrumbs_in_panes(&layout, pane));
        }
        assert!(!breadcrumbs_in_panes(&layout, other_tab));

        let base = std::env::temp_dir().join("fyler-generated");
        let path_left = base.join("fyler");
        let path_right = path_left.join("docs");
        let path_below = path_left.join("src");
        for (path, folder) in [
            (&path_left, "fyler"),
            (&path_right, "docs"),
            (&path_below, "src"),
        ] {
            let crumbs = Trail::for_root(path);
            assert_eq!(crumbs.rows.last().unwrap().label, folder);
            assert_eq!(crumbs.rows.last().unwrap().path, *path);
        }
        assert_eq!(
            trail_destination(&path_right, &path_right, &path_left),
            Some(path_left.as_path())
        );
        assert_eq!(trail_destination(&path_left, &path_right, &path_left), None);
        assert_eq!(
            trail_destination(&path_below, &path_right, &path_left),
            None
        );
    }

    #[test]
    fn child_action_uses_the_exact_current_root_tick_id_name_and_baseline_kind() {
        use fyler_core::{editor::EditorLine, path::TreePath, tree::BaselineEntry};

        let root = std::env::temp_dir().join("trail-generated");
        let a = BaselineEntry {
            id: EntryId(1),
            path: TreePath::parse("確認"),
            kind: EntryKind::Dir,
        };
        let b = BaselineEntry {
            id: EntryId(2),
            path: TreePath::parse("link"),
            kind: EntryKind::Symlink,
        };
        let c = BaselineEntry {
            id: EntryId(3),
            path: TreePath::parse("確認/nested"),
            kind: EntryKind::Dir,
        };
        let mut baseline = BaselineTree::new(root.clone());
        baseline.insert_with_meta(a, Default::default());
        baseline.insert_with_meta(b, Default::default());
        baseline.insert_with_meta(c, Default::default());
        let mut snapshot = EditorSnapshot {
            changedtick: 42,
            lines: [
                EditorLine::new("/1 確認/"),
                EditorLine::new("/3 \tnested/"),
                EditorLine::new("/2 link/"),
            ]
            .into(),
            ..EditorSnapshot::empty()
        };
        let target = |line, n, changedtick| TrailTarget::Child {
            line,
            entry: EntryId(n),
            changedtick,
        };
        assert_eq!(
            trail_navigation(&root, &root, &target(0, 1, 42), &snapshot, &baseline),
            Some(root.join("確認"))
        );
        for rejected in [
            target(0, 2, 42),
            target(0, 1, 41),
            target(1, 3, 42),
            target(2, 2, 42),
        ] {
            assert_eq!(
                trail_navigation(&root, &root, &rejected, &snapshot, &baseline),
                None
            );
        }
        assert_eq!(
            trail_navigation(
                &root,
                &root.join("elsewhere"),
                &target(0, 1, 42),
                &snapshot,
                &baseline
            ),
            None
        );
        snapshot.lines = [EditorLine::new("/1 edited/")].into();
        assert_eq!(
            trail_navigation(&root, &root, &target(0, 1, 42), &snapshot, &baseline),
            None
        );
        snapshot.lines = [EditorLine::new("/1 確認/")].into();
        snapshot.dirty = true;
        assert_eq!(
            trail_navigation(&root, &root, &target(0, 1, 42), &snapshot, &baseline),
            None
        );
    }

    #[test]
    fn trail_children_only_show_bounded_metadata_backed_immediate_directories() {
        use fyler_core::{editor::EditorLine, fileinfo::FileInfo};
        use view::TrailChildren;
        let local = FileInfo {
            baseline_name: "file".into(),
            baseline_is_directory: false,
            size: None,
            modified: None,
            is_placeholder: false,
        };
        let cloud = FileInfo {
            is_placeholder: true,
            ..local.clone()
        };
        let mut listing = vec![
            EditorLine::new("/1 src/"),
            EditorLine::new("/2 \tnested/"),
            EditorLine::new("/3 file"),
            EditorLine::new("/4 cloud/"),
            EditorLine::new("/5 old-frame/"),
            EditorLine::new("unsaved/"),
        ];
        let mut infos = [
            (EntryId(1), local.clone()),
            (EntryId(2), local.clone()),
            (EntryId(3), local.clone()),
            (EntryId(4), cloud),
        ]
        .into_iter()
        .collect::<std::collections::HashMap<_, _>>();
        let snapshot = EditorSnapshot {
            lines: listing.clone().into(),
            changedtick: 27,
            ..EditorSnapshot::empty()
        };
        let shown = TrailChildren::for_listing(&snapshot, &infos);
        assert_eq!(
            shown.rows,
            vec![(
                "src".to_owned(),
                TrailTarget::Child {
                    line: 0,
                    entry: EntryId(1),
                    changedtick: 27
                }
            )]
        );
        assert!(!shown.shortened);
        for n in 7..37 {
            listing.push(EditorLine::new(format!("/{n} child-{n}/")));
            infos.insert(EntryId(n), local.clone());
        }
        let large = EditorSnapshot {
            lines: listing.into(),
            ..snapshot
        };
        let shown = TrailChildren::for_listing(&large, &infos);
        assert_eq!(shown.rows.len(), 16);
        assert!(shown.shortened);
        let dirty = EditorSnapshot {
            dirty: true,
            ..large
        };
        assert!(TrailChildren::for_listing(&dirty, &infos).rows.is_empty());
    }

    #[test]
    fn trail_is_off_by_default_and_only_pauses_in_a_narrow_workspace() {
        use view::{TrailState, TrailVisibility};
        let mut trail = TrailState::default();
        assert_eq!(trail.visibility(1200.), TrailVisibility::Off);
        trail.toggle();
        assert_eq!(trail.visibility(599.), TrailVisibility::Paused);
        assert_eq!(trail.visibility(600.), TrailVisibility::On);
        trail.toggle();
        assert_eq!(trail.visibility(1200.), TrailVisibility::Off);
    }

    #[test]
    fn trail_retains_current_folder_and_limits_deeper_paths() {
        let mut root = std::env::temp_dir();
        for n in 0..99 {
            root.push(format!("generated-{n}"));
        }
        let model = Trail::for_root(&root);
        assert!(model.shortened);
        assert_eq!(model.rows.len(), 24);
        assert_eq!(model.rows.last().unwrap().path, root);
        assert_eq!(model.rows.last().unwrap().indent, 4);
    }

    #[test]
    fn command_keeps_actual_prompt_byte_caret_and_owned_preedit_separate() {
        let state = CmdlineState {
            prompt: '/',
            content: "前後".into(),
            cursor: 3,
        };
        let drawing = CommandLine::from_neovim(&state, "かな");
        assert_eq!(drawing.text, "/前かな後");
        assert_eq!(drawing.caret, "/前".len());
        assert_eq!(&drawing.text[drawing.preedit], "かな");
        assert_eq!(state.content, "前後");

        let state = CmdlineState {
            prompt: ':',
            content: "行\ntail".into(),
            cursor: 1,
        };
        let drawing = CommandLine::from_neovim(&state, "");
        assert_eq!(drawing.text, ":行␊tail");
        assert_eq!(drawing.caret, 1);
        assert_eq!(drawing.preedit, 1..1);
    }

    #[tokio::test]
    #[ignore = "requires Neovim; exercises the actual command line feeding the Studio footer"]
    async fn real_neovim_command_and_search_feed_the_footer_without_becoming_gui_input()
    -> anyhow::Result<()> {
        use anyhow::Context as _;
        use fyler_core::editor::{
            EditorCommand, EditorEngine, EditorEvent, EditorLine, Key, KeyInput, Mode,
        };
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::{path::PathBuf, time::Duration};

        let fixture = tempfile::tempdir()?;
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let (engine, mut events) =
            NvimEngine::start_with_grid(NvimConfig::new(exe, fixture.path().into()), 40, 8).await?;
        engine.set_initial_lines(vec![EditorLine::new("/1 生成.txt")])?;
        let wait = Duration::from_secs(3);
        let tick = tokio::time::timeout(wait, async {
            loop {
                let snapshot = engine.snapshot();
                if snapshot
                    .lines
                    .first()
                    .is_some_and(|line| line.text.contains("生成"))
                {
                    break snapshot.changedtick;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("fixture listing")?;
        let send_key = |key| {
            engine.send(EditorCommand::Key(KeyInput {
                key,
                mods: Default::default(),
            }))
        };
        for (prompt, text) in [(':', "cd 確認"), ('/', "生成")] {
            send_key(Key::Char(prompt))?;
            engine.send(EditorCommand::Text(text.into()))?;
            send_key(Key::Left)?;
            let expected_caret = text.char_indices().next_back().unwrap().0;
            let state = tokio::time::timeout(wait, async {
                while let Some(event) = events.recv().await {
                    if let EditorEvent::CmdlineShow(state) = event
                        && state.prompt == prompt
                        && state.content == text
                        && state.cursor == expected_caret
                    {
                        return Some(state);
                    }
                }
                None
            })
            .await?
            .context("Neovim command line and byte caret")?;
            let command = CommandLine::from_neovim(&state, "");
            assert_eq!(command.text, format!("{prompt}{text}"));
            assert_eq!(command.caret, prompt.len_utf8() + expected_caret);
            assert!(command.preedit.is_empty());

            send_key(Key::Esc)?;
            tokio::time::timeout(wait, async {
                while let Some(event) = events.recv().await {
                    if matches!(event, EditorEvent::CmdlineHide) {
                        return Some(());
                    }
                }
                None
            })
            .await?
            .context("Neovim command close")?;
        }
        tokio::time::timeout(wait, async {
            while engine.snapshot().mode != Mode::Normal {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(engine.snapshot().changedtick, tick);
        assert!(!engine.snapshot().dirty);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires Neovim; uses only a generated root and the real Index listing"]
    async fn real_index_trail_child_uses_the_checked_root_loader_target() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use fyler_core::{
            editor::{EditorCommand, EditorEngine, Key, KeyInput},
            id::IdAllocator,
        };
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use fyler_fsops::scan::{ScanOptions, scan_baseline_shallow_with};
        use std::time::Duration;

        let fixture = tempfile::tempdir()?;
        let root = fixture.path().to_path_buf();
        let child = root.join("確認 A");
        std::fs::create_dir_all(child.join("nested"))?;
        std::fs::create_dir(root.join("a"))?;
        std::fs::write(root.join("neighbor.txt"), b"generated fixture")?;
        let exe = std::env::var_os("FYLER_NVIM_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "nvim".into());
        let mut ids = IdAllocator::new();
        let baseline = scan_baseline_shallow_with(&root, &mut ids, &ScanOptions::default())?;
        let (engine, _events) =
            NvimEngine::start_with_grid(NvimConfig::new(exe, root.clone()), 40, 8).await?;
        let controller =
            crate::save_flow::SaveController::new(root.clone(), ids, baseline, engine.clone());
        engine.set_initial_lines(controller.visible_lines())?;
        let wait = Duration::from_secs(3);
        let snapshot = tokio::time::timeout(wait, async {
            loop {
                let snapshot = engine.snapshot();
                if snapshot.lines.len() == 3 && !snapshot.dirty {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let data = view::TrailChildren::for_listing(&snapshot, &controller.visible_file_infos());
        assert_eq!(data.rows.len(), 2);
        let (_, target) = data
            .rows
            .iter()
            .find(|(label, _)| label == "確認 A")
            .context("expected direct child in Trail")?;
        assert_eq!(
            trail_navigation(&root, &root, target, &snapshot, controller.baseline()),
            Some(child),
        );

        // Editing the actual pane invalidates the displayed target before
        // any navigation is dispatched. Never write the edit to disk.
        let key = |key| {
            EditorCommand::Key(KeyInput {
                key,
                mods: Default::default(),
            })
        };
        engine.send(key(Key::Char('A')))?;
        engine.send(EditorCommand::Text("-draft".into()))?;
        engine.send(key(Key::Esc))?;
        let edited = tokio::time::timeout(wait, async {
            loop {
                let snapshot = engine.snapshot();
                if snapshot.dirty && snapshot.mode == Mode::Normal {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(
            trail_navigation(&root, &root, target, &edited, controller.baseline()),
            None
        );
        Ok(())
    }

    #[test]
    fn hints_are_remapped_and_not_invented_for_unbound_actions() {
        let entry = |key: &str, description: &str| HelpEntry {
            command: key.into(),
            description: description.into(),
        };
        assert_eq!(
            terminal_hints(&[
                entry("ff / g/", EditorAction::FilePicker.description()),
                entry(":w", "Save changes"),
                entry("<C-l>", EditorAction::PaneFocusNext.description()),
            ]),
            "ff Find · :w Review · <C-l> Pane"
        );
        assert_eq!(terminal_hints(&[entry(":w", "Save changes")]), ":w Review");
    }
}
