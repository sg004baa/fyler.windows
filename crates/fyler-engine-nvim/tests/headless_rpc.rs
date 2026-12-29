use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use fyler_core::editor::{
    BlockSelectionPoint, BlockSelectionSpan, EditorCommand, EditorEngine, EditorEvent, EditorLine,
    EditorMessage, FoldOp, Key, KeyInput, MessageKind, Mode, Modifiers, SearchHighlight,
};
use fyler_core::keymap::{default_leader, resolve_bindings};
use fyler_core::pane::PaneAction;
use fyler_core::transfer::TransferKind;
use fyler_engine_nvim::{NvimConfig, NvimEngine};
use tokio::sync::mpsc::UnboundedReceiver;

// 実nvimを起動する統合テストは重い共有リソースなので直列化する
// (並列だと2つのnvim起動が競合しpoll timeoutでフラキーになる)。
static NVIM_TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn edit_command_requests_refresh_without_reloading_the_virtual_buffer() -> anyhow::Result<()>
{
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start_with_grid(NvimConfig::new(exe, std::env::current_dir()?), 38, 8).await?;
    engine.set_initial_lines(vec![EditorLine::new("/001 a.txt")])?;
    wait_for(&engine, |line| line == "/001 a.txt").await?;

    for (command, expected, dirty) in [("e", "/001 a.txt", false), ("edit  ", "/001 a.txtx", true)]
    {
        if dirty {
            for key in [Key::Char('A'), Key::Char('x'), Key::Esc] {
                engine.send(key_command(key))?;
            }
            wait_for(&engine, |line| line == expected).await?;
        }
        engine.send(key_command(Key::Char(':')))?;
        engine.send(EditorCommand::Text(command.to_owned()))?;
        engine.send(key_command(Key::Enter))?;
        wait_for_event(&mut events, |event| {
            matches!(event, EditorEvent::RefreshRequested)
        })
        .await
        .with_context(|| {
            format!(":{command} did not leave the command line via the Refresh route")
        })?;
        assert_eq!(engine.snapshot().lines[0].text.as_ref(), expected);
        assert_eq!(engine.snapshot().dirty, dirty);
    }
    engine.send(key_command(Key::Char('u')))?;
    wait_for(&engine, |line| line == "/001 a.txt").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn undo_after_partial_save_keeps_successes_and_reverts_only_pending_edits()
-> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 a.txt"),
        EditorLine::new("/002 c.txt"),
    ])?;
    wait_for_lines(&engine, |lines| {
        lines
            .first()
            .is_some_and(|line| line.text.as_ref() == "/001 a.txt")
    })
    .await?;
    engine.send(EditorCommand::ReconcileWithEdits {
        baseline: vec![EditorLine::new("/001 b.txt"), EditorLine::new("/002 c.txt")],
        edited: vec![EditorLine::new("/001 b.txt"), EditorLine::new("/002 d.txt")],
        cursor_line: Some(1),
    })?;
    wait_for_lines(&engine, |lines| {
        lines
            .get(1)
            .is_some_and(|line| line.text.as_ref() == "/002 d.txt")
    })
    .await?;
    assert!(engine.snapshot().dirty);
    engine.send(key_command(Key::Char('u')))?;
    wait_for_lines(&engine, |lines| {
        lines
            .get(1)
            .is_some_and(|line| line.text.as_ref() == "/002 c.txt")
    })
    .await?;
    assert_eq!(engine.snapshot().lines[0].text.as_ref(), "/001 b.txt");
    assert!(!engine.snapshot().dirty);
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::UndoRequested)
            || matches!(event, EditorEvent::Message(message) if message.kind == MessageKind::Error)
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn commit_lock_checks_the_live_revision_and_leaves_the_other_pane_editable()
-> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let config = NvimConfig::new(nvim_exe, std::env::current_dir()?);
    let (files, mut events) = NvimEngine::start_with_grid(config.clone(), 38, 8).await?;
    let (scratch, _scratch_events) = NvimEngine::start_with_grid(config, 38, 8).await?;
    files.set_initial_lines(vec![EditorLine::new("/001 a.txt")])?;
    scratch.set_initial_lines(vec![EditorLine::new("/001 scratch")])?;
    wait_for(&files, |line| line == "/001 a.txt").await?;
    wait_for(&scratch, |line| line == "/001 scratch").await?;

    let initial_tick = files.snapshot().changedtick;
    for key in ['0', 'f', 'a', 'r', 'b', ':', 'w'] {
        files.send(key_command(Key::Char(key)))?;
    }
    files.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CommitRequested { lines, .. } if lines[0].text.as_ref() == "/001 b.txt")
    }).await?;
    let changedtick = files.snapshot().changedtick;
    assert!(!files.lock_for_commit(initial_tick).await?);
    assert!(files.lock_for_commit(changedtick).await?);

    scratch.send(key_command(Key::Char('A')))?;
    scratch.send(key_command(Key::Char('x')))?;
    scratch.send(key_command(Key::Esc))?;
    wait_for(&scratch, |line| line == "/001 scratchx").await?;
    assert_eq!(files.snapshot().lines[0].text.as_ref(), "/001 b.txt");
    for (engine, expected) in [(&files, "b.txt"), (&scratch, "scratchx")] {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let grid = engine.grid().expect("grid attached");
                if grid.frame > 0
                    && grid.rows[0]
                        .iter()
                        .map(|cell| cell.text.as_ref())
                        .collect::<String>()
                        .starts_with(expected)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| format!("visible grid did not show {expected}"))?;
    }
    files.acknowledge_grid_update();
    let files_snapshot = files.snapshot();
    let scratch_snapshot = scratch.snapshot();
    files.send(EditorCommand::ResizeGrid {
        columns: 24,
        rows: 6,
    })?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::GridUpdated)
    })
    .await?;
    files.acknowledge_grid_update();
    let files_grid = files.grid().expect("grid attached");
    assert_eq!(files_grid.rows.len(), 6);
    assert!(files_grid.rows.iter().all(|row| row.len() == 24));
    assert_eq!(scratch.grid().expect("grid attached").rows.len(), 8);
    assert_eq!(files.snapshot().lines[0].text, files_snapshot.lines[0].text);
    assert_eq!(
        scratch.snapshot().lines[0].text,
        scratch_snapshot.lines[0].text
    );
    files.send(EditorCommand::SetModifiable(true))?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn windows_properties_requests_include_the_visual_range() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 alpha"),
        EditorLine::new("/002 beta"),
    ])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    engine.send(key_command(Key::Char('V')))?;
    engine.send(key_command(Key::Char('j')))?;
    engine.send(EditorCommand::Key(KeyInput {
        key: Key::Enter,
        mods: Modifiers {
            alt: true,
            ..Modifiers::default()
        },
    }))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::Properties { first: 0, last: 1 })
    })
    .await
    .context("Alt+Enter did not request properties for the selection")?;

    engine.send(key_command(Key::Esc))?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await?;
    engine.send(EditorCommand::Text("1,2FylerProperties".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::Properties { first: 0, last: 1 })
    })
    .await
    .context(":FylerProperties did not pass its range")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn spawn_attach_and_edit_updates_snapshot() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    assert!(engine.snapshot().revision >= 1);
    engine.set_initial_lines(vec![EditorLine::new("/001 alpha")])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    engine.send(key_command(Key::Char('v')))?;
    wait_for_mode(&engine, Mode::Visual).await?;
    let visual_snapshot = engine.snapshot();
    assert_eq!(visual_snapshot.visual_start, Some(visual_snapshot.cursor));
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    assert_eq!(engine.snapshot().visual_start, None);

    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ActivateLine { line: 0 })
    })
    .await?;
    engine.send(key_command(Key::Backspace))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::NavigateParent)
    })
    .await?;
    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('.')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ToggleHidden)
    })
    .await
    .context("g. did not emit ToggleHidden")?;
    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('y')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::YankPath { line: 0 })
    })
    .await
    .context("gy did not emit YankPath")?;
    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('o')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::OpenWith { line: 0 })
    })
    .await
    .context("go did not emit OpenWith")?;
    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('s')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::DirSizeRequested { line: 0 })
    })
    .await
    .context("gs did not emit DirSizeRequested")?;

    engine.send(EditorCommand::Key(KeyInput {
        key: Key::Char('i'),
        mods: Modifiers::default(),
    }))?;
    engine.send(EditorCommand::Text("X".to_owned()))?;
    wait_for(&engine, |line| line == "/001 Xalpha").await?;
    engine.send(key_command(Key::Esc))?;

    engine.send(EditorCommand::RequestCommit)?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CommitRequested { .. })
    })
    .await?;

    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await?;
    engine.send(key_command(Key::Esc))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineHide)
    })
    .await?;

    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await?;
    engine.send(EditorCommand::Text("qa!".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::EngineCrashed { .. })
    })
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn custom_leader_pane_keymap_emits_split_action() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (bindings, warnings) = resolve_bindings(
        default_leader(),
        &[("<leader>s".into(), "pane_split_horizontal".into())],
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut config = NvimConfig::new(nvim_exe, root);
    config.bindings = bindings;
    let (engine, mut events) = NvimEngine::start(config).await?;

    engine.send(key_command(Key::Char(',')))?;
    engine.send(key_command(Key::Char('s')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::PaneAction(PaneAction::SplitHorizontal))
    })
    .await
    .context("pane split key did not emit PaneAction")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn file_picker_keymap_emits_open_request() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('/')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::OpenFilePicker)
    })
    .await
    .context("g/ did not emit OpenFilePicker")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn recycle_bin_command_emits_request_for_optional_drive() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    for (command, drive) in [("RecycleBin", None), ("recyclebin d:", Some('D'))] {
        engine.send(key_command(Key::Char(':')))?;
        wait_for_mode(&engine, Mode::Cmdline).await?;
        engine.send(EditorCommand::Text(command.to_owned()))?;
        engine.send(key_command(Key::Enter))?;
        wait_for_event(&mut events, |event| {
            matches!(
                event,
                EditorEvent::OpenRecycleBin { drive: actual } if *actual == drive
            )
        })
        .await?;
    }
    engine.send(key_command(Key::Char(':')))?;
    wait_for_mode(&engine, Mode::Cmdline).await?;
    engine.send(EditorCommand::Text("recyclebin C:/".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::Message(message) if message.kind == fyler_core::editor::MessageKind::Error && message.text.contains("X:"))
    }).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn dock_focus_and_anchor_keymaps_emit_distinct_requests() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(key_command(Key::Char(',')))?;
    engine.send(key_command(Key::Char('e')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ToggleDockFocus)
    })
    .await
    .context("<leader>e did not emit ToggleDockFocus")?;

    engine.send(key_command(Key::Char(',')))?;
    engine.send(key_command(Key::Char('a')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ToggleAnchor)
    })
    .await
    .context("<leader>a did not emit ToggleAnchor")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn custom_leader_binding_fires_once_and_unmap_removes_default() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let space = KeyInput {
        key: Key::Char(' '),
        mods: Modifiers::default(),
    };
    let (bindings, warnings) = resolve_bindings(
        space,
        &[
            ("<leader>f".into(), "file_picker".into()),
            ("g.".into(), "none".into()),
        ],
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut config = NvimConfig::new(nvim_exe, root);
    config.bindings = bindings;
    let (engine, mut events) = NvimEngine::start(config).await?;

    engine.send(key_command(Key::Char(' ')))?;
    engine.send(key_command(Key::Char('f')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::OpenFilePicker)
    })
    .await?;
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::OpenFilePicker)
    })
    .await?;

    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('.')))?;
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::ToggleHidden)
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn custom_ctrl_w_trie_dispatches_and_blocks_unknown_keys() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (bindings, warnings) = resolve_bindings(
        default_leader(),
        &[("<C-w>x".into(), "pane_focus_next".into())],
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut config = NvimConfig::new(nvim_exe, root);
    config.bindings = bindings;
    let (engine, mut events) = NvimEngine::start(config).await?;

    let ctrl_w = EditorCommand::Key(KeyInput {
        key: Key::Char('w'),
        mods: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    });
    engine.send(ctrl_w.clone())?;
    engine.send(key_command(Key::Char('x')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::PaneAction(PaneAction::FocusNext))
    })
    .await?;

    engine.send(ctrl_w)?;
    engine.send(key_command(Key::Char('z')))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::Message(message)
                if message.kind == MessageKind::Info && message.text == "This key is not available"
        )
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn space_preview_preserves_leader_chords_and_insert_text() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/1 日本語.txt")])?;
    wait_for(&engine, |line| line == "/1 日本語.txt").await?;
    let preview = |event: &EditorEvent| matches!(event, EditorEvent::Preview { line: None });

    engine.send(key_command(Key::Char(' ')))?;
    wait_for_event(&mut events, preview)
        .await
        .context("plain Space did not open popup preview")?;
    for key in [',', 'p'] {
        engine.send(key_command(Key::Char(key)))?;
    }
    wait_for_event(&mut events, preview)
        .await
        .context(",p preview chord did not fire")?;
    for key in [',', 'w'] {
        engine.send(key_command(Key::Char(key)))?;
    }
    let accidental_preview = std::cell::Cell::new(false);
    wait_for_event(&mut events, |event| {
        accidental_preview.set(accidental_preview.get() || preview(event));
        matches!(event, EditorEvent::MoveTabWindow)
    })
    .await
    .context(",w did not move the tab")?;
    assert!(!accidental_preview.get());

    for key in [Key::Char('A'), Key::Char(' '), Key::Char('X'), Key::Esc] {
        engine.send(key_command(key))?;
    }
    wait_for(&engine, |line| line == "/1 日本語.txt X").await?;
    assert_no_event(&mut events, preview).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn pane_commands_use_the_existing_lifecycle_actions_without_native_windows()
-> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;

    for (name, expected) in [
        ("FylerPaneSplit", PaneAction::SplitHorizontal),
        ("FylerPaneVSplit", PaneAction::SplitVertical),
        ("FylerPaneClose", PaneAction::Close),
        ("FylerPaneNext", PaneAction::FocusNext),
        ("FylerPanePrevious", PaneAction::FocusPrevious),
        ("FylerPaneLeft", PaneAction::FocusLeft),
        ("FylerPaneRight", PaneAction::FocusRight),
        ("FylerPaneUp", PaneAction::FocusUp),
        ("FylerPaneDown", PaneAction::FocusDown),
    ] {
        engine.send(key_command(Key::Char(':')))?;
        engine.send(EditorCommand::Text(name.into()))?;
        engine.send(key_command(Key::Enter))?;
        wait_for_event(
            &mut events,
            |event| matches!(event, EditorEvent::PaneAction(action) if *action == expected),
        )
        .await
        .with_context(|| format!(":{name} did not emit {expected:?}"))?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn keys_target_binding_feeds_keys_without_remap() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    // ";" = ":" (issue #38の例) と、noremap相当であることを確認するための
    // "a" = "gd" ("gd" 自体もfylerのバインドなので、remapされていれば
    // NavigateIntoが発火してしまう) を同時に検証する。
    let (bindings, warnings) = resolve_bindings(
        default_leader(),
        &[(";".into(), ":".into()), ("a".into(), "gd".into())],
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut config = NvimConfig::new(nvim_exe, root);
    config.bindings = bindings;
    let (engine, mut events) = NvimEngine::start(config).await?;

    engine.send(key_command(Key::Char(';')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context("\";\" did not feed \":\" into the cmdline")?;
    engine.send(key_command(Key::Esc))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineHide)
    })
    .await?;

    engine.send(key_command(Key::Char('a')))?;
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::NavigateInto { .. })
    })
    .await
    .context("Keys bindings must install noremap; \"a\" must not trigger the \"gd\" binding")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn transfer_keymaps_emit_normal_and_visual_requests() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 a.txt"),
        EditorLine::new("/002 b.txt"),
        EditorLine::new("/003 c.txt"),
    ])?;
    wait_for(&engine, |line| line == "/001 a.txt").await?;

    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('m')))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::TransferRequested {
                kind: TransferKind::Move,
                lines
            } if lines == &[0]
        )
    })
    .await
    .context("gm did not emit a move TransferRequested")?;

    engine.send(key_command(Key::Char('V')))?;
    engine.send(key_command(Key::Down))?;
    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('c')))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::TransferRequested {
                kind: TransferKind::Copy,
                lines
            } if lines == &[0, 1]
        )
    })
    .await
    .context("visual gc did not emit a ranged copy TransferRequested")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn clipboard_copy_and_cut_keymaps_emit_normal_and_visual_requests() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 a.txt"),
        EditorLine::new("/002 b.txt"),
        EditorLine::new("/003 c.txt"),
    ])?;
    wait_for(&engine, |line| line == "/001 a.txt").await?;

    engine.send(EditorCommand::Key(KeyInput {
        key: Key::Char('c'),
        mods: Modifiers {
            ctrl: true,
            alt: false,
            shift: false,
        },
    }))?;
    wait_for_event(
        &mut events,
        |event| matches!(event, EditorEvent::ClipboardCopyRequested { lines } if lines == &[0]),
    )
    .await
    .context("<C-c> did not emit ClipboardCopyRequested")?;

    engine.send(key_command(Key::Char('V')))?;
    engine.send(key_command(Key::Down))?;
    engine.send(EditorCommand::Key(KeyInput {
        key: Key::Char('x'),
        mods: Modifiers {
            ctrl: true,
            alt: false,
            shift: false,
        },
    }))?;
    wait_for_event(
        &mut events,
        |event| matches!(event, EditorEvent::ClipboardCutRequested { lines } if lines == &[0, 1]),
    )
    .await
    .context("visual Ctrl+X did not emit a ranged ClipboardCutRequested")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn clipboard_paste_keymap_emits_request_at_cursor_line() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 a.txt"),
        EditorLine::new("/002 b.txt"),
    ])?;
    wait_for(&engine, |line| line == "/001 a.txt").await?;

    engine.send(key_command(Key::Down))?;
    engine.send(EditorCommand::Key(KeyInput {
        key: Key::Char('v'),
        mods: Modifiers {
            ctrl: true,
            alt: false,
            shift: false,
        },
    }))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ClipboardPasteRequested { line: 1 })
    })
    .await
    .context("<C-v> did not emit ClipboardPasteRequested at the cursor line")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn character_waiting_commands_do_not_block_following_input() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha.txt")])?;
    wait_for(&engine, |line| line == "/001 alpha.txt").await?;

    engine.send(key_command(Key::Char('c')))?;
    engine.send(key_command(Key::Char('i')))?;
    engine.send(key_command(Key::Char('w')))?;
    wait_for_mode(&engine, Mode::Insert)
        .await
        .context("ciw did not reach Insert mode")?;

    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;

    let revision = engine.snapshot().revision;
    engine.send(key_command(Key::Char('f')))?;
    engine.send(key_command(Key::Char('x')))?;
    wait_for_revision_after(&engine, revision)
        .await
        .context("fx did not complete after character wait")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn set_initial_lines_with_multiple_lines_has_no_duplication() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    // イベント受信端はエンジンのイベント送信が閉じないよう関数終了まで保持する。
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    // 3つの異なる行を投入する。旧バグでは末尾2行が重複して5行に化けた。
    engine.set_initial_lines(vec![
        EditorLine::new("/001 a.txt"),
        EditorLine::new("/002 hoge.csv"),
        EditorLine::new("/003 test.txt"),
    ])?;

    // 件数と全行一致で安定するまで待つ(既存 wait_for は先頭行しか見ないため不十分)。
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = engine.snapshot();
            let lines = &snapshot.lines;
            if lines.len() == 3
                && lines[0].text.as_ref() == "/001 a.txt"
                && lines[1].text.as_ref() == "/002 hoge.csv"
                && lines[2].text.as_ref() == "/003 test.txt"
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("initial lines did not stabilize to 3 unique lines"))?;

    let snapshot = engine.snapshot();
    // 重複しないことの核心: 5行ではなく厳密に3行。
    assert_eq!(
        snapshot.lines.len(),
        3,
        "expected exactly 3 lines with no duplication, got {}: {:?}",
        snapshot.lines.len(),
        snapshot.lines
    );
    // 各行が投入順どおりの内容であること。
    assert_eq!(snapshot.lines[0].text.as_ref(), "/001 a.txt");
    assert_eq!(snapshot.lines[1].text.as_ref(), "/002 hoge.csv");
    assert_eq!(snapshot.lines[2].text.as_ref(), "/003 test.txt");

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn modifiable_blocks_normal_mode_edits_until_reenabled() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(EditorCommand::SetLines {
        lines: vec![EditorLine::new("/001 alpha")],
        cursor_line: None,
    })?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    let revision = engine.snapshot().revision;
    engine.send(EditorCommand::SetModifiable(false))?;
    wait_for_revision_after(&engine, revision).await?;
    let revision = engine.snapshot().revision;
    engine.send(key_command(Key::Char('x')))?;
    wait_for_revision_after(&engine, revision).await?;
    assert_eq!(engine.snapshot().lines[0].text.as_ref(), "/001 alpha");

    let revision = engine.snapshot().revision;
    engine.send(EditorCommand::SetModifiable(true))?;
    wait_for_revision_after(&engine, revision).await?;
    engine.send(key_command(Key::Char('x')))?;
    wait_for(&engine, |line| line == "/001 lpha").await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn bookmark_command_emits_jump_request() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("FylerBookmark x".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::JumpBookmark {
                query: Some(query)
            } if query == "x"
        )
    })
    .await
    .context(":FylerBookmark x did not emit JumpBookmark")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn undo_command_emits_undo_request() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("FylerUndo".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::UndoRequested)
    })
    .await
    .context(":FylerUndo did not emit UndoRequested")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn u_key_emits_undo_request_when_buffer_is_clean() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha.txt")])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 alpha.txt"
    })
    .await?;

    engine.send(key_command(Key::Char('u')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::UndoStageRequested { .. })
    })
    .await
    .context("`u` on a clean buffer did not emit UndoRequested")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn u_key_performs_text_undo_without_undo_request_when_buffer_is_dirty() -> anyhow::Result<()>
{
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha.txt")])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 alpha.txt"
    })
    .await?;

    // 実キー入力でバッファをdirtyにする(プログラム的な再描画ではなく、
    // ユーザー編集としてundo履歴に載る)。
    engine.send(key_command(Key::Char('i')))?;
    wait_for_mode(&engine, Mode::Insert).await?;
    engine.send(EditorCommand::Text("beta".to_owned()))?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 betaalpha.txt"
    })
    .await?;

    // dirty中の`u`はテキストundoとして行を編集前へ戻す。
    engine.send(key_command(Key::Char('u')))?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 alpha.txt"
    })
    .await?;

    // ファイル操作undoへは流れない: 拒否メッセージすら出さず、テキストundoのみ効く。
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::UndoStageRequested { .. })
    })
    .await
    .context("`u` on a dirty buffer must not emit UndoRequested")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn navigate_into_and_cd_commands_emit_root_change_requests() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 directory/")])?;
    wait_for(&engine, |line| line == "/001 directory/").await?;
    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('d')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::NavigateInto { line: 0 })
    })
    .await
    .context("gd did not emit NavigateInto")?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("FylerCd ../target".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::ChangeDirectory {
                query: Some(query)
            } if query == "../target"
        )
    })
    .await
    .context(":FylerCd ../target did not emit ChangeDirectory")?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("FylerCd".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ChangeDirectory { query: None })
    })
    .await
    .context(":FylerCd did not emit ChangeDirectory without a query")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn history_and_refresh_keymaps_and_commands_emit_expected_events() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    let ctrl_key = |character: char| {
        EditorCommand::Key(KeyInput {
            key: Key::Char(character),
            mods: Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        })
    };

    engine.send(ctrl_key('p'))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::HistoryBack)
    })
    .await
    .context("<C-p> did not emit HistoryBack")?;

    engine.send(ctrl_key('n'))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::HistoryForward)
    })
    .await
    .context("<C-n> did not emit HistoryForward")?;

    engine.send(ctrl_key('r'))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::RefreshRequested)
    })
    .await
    .context("<C-r> did not emit RefreshRequested")?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("FylerBack".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::HistoryBack)
    })
    .await
    .context(":FylerBack did not emit HistoryBack")?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("FylerForward".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::HistoryForward)
    })
    .await
    .context(":FylerForward did not emit HistoryForward")?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("FylerRefresh".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::RefreshRequested)
    })
    .await
    .context(":FylerRefresh did not emit RefreshRequested")?;

    // command_aliases: :back / :forward / :reload の書き換え(<CR>直前のrewrite_command_alias)。
    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("back".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::HistoryBack)
    })
    .await
    .context(":back alias did not emit HistoryBack")?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("forward".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::HistoryForward)
    })
    .await
    .context(":forward alias did not emit HistoryForward")?;

    engine.send(key_command(Key::Char(':')))?;
    engine.send(EditorCommand::Text("reload".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ReloadConfigRequested)
    })
    .await
    .context(":reload alias did not emit ReloadConfigRequested")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn new_command_aliases_emit_events_and_q_keeps_engine_alive() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    for (command, expected) in [
        ("config", "config"),
        ("reload", "reload"),
        ("refresh", "refresh"),
        ("max", "max"),
        ("min", "min"),
        ("q", "q"),
    ] {
        engine.send(key_command(Key::Char(':')))?;
        engine.send(EditorCommand::Text(command.to_owned()))?;
        engine.send(key_command(Key::Enter))?;
        match expected {
            "config" => {
                wait_for_event(&mut events, |e| {
                    matches!(e, EditorEvent::OpenConfigRequested)
                })
                .await?
            }
            "reload" => {
                wait_for_event(&mut events, |e| {
                    matches!(e, EditorEvent::ReloadConfigRequested)
                })
                .await?
            }
            "refresh" => {
                wait_for_event(&mut events, |e| matches!(e, EditorEvent::RefreshRequested)).await?
            }
            "max" => {
                wait_for_event(&mut events, |e| {
                    matches!(e, EditorEvent::WindowMaximizeRequested)
                })
                .await?
            }
            "min" => {
                wait_for_event(&mut events, |e| {
                    matches!(e, EditorEvent::WindowMinimizeRequested)
                })
                .await?
            }
            "q" => {
                wait_for_event(&mut events, |e| {
                    matches!(e, EditorEvent::WindowCloseRequested)
                })
                .await?
            }
            _ => unreachable!(),
        }
        assert!(engine.snapshot().revision > 0);
    }
    engine.set_initial_lines(vec![EditorLine::new("/001 still alive")])?;
    wait_for(&engine, |line| line == "/001 still alive").await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn reconfiguring_bindings_removes_stale_maps_and_preserves_fixed_defaults()
-> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (first, warnings) = resolve_bindings(
        default_leader(),
        &[
            ("<leader>f".into(), "file_picker".into()),
            ("o".into(), "file_picker".into()),
            ("n".into(), "toggle_hidden".into()),
        ],
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let mut config = NvimConfig::new(nvim_exe, root);
    config.bindings = first;
    let (engine, mut events) = NvimEngine::start(config).await?;
    engine.send(key_command(Key::Char(',')))?;
    engine.send(key_command(Key::Char('f')))?;
    wait_for_event(&mut events, |e| matches!(e, EditorEvent::OpenFilePicker)).await?;

    let (second, warnings) = resolve_bindings(
        default_leader(),
        &[("<leader>g".into(), "toggle_hidden".into())],
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    engine.send(EditorCommand::ConfigureBindings(second))?;
    engine.send(key_command(Key::Char(',')))?;
    engine.send(key_command(Key::Char('f')))?;
    assert_no_event(&mut events, |e| matches!(e, EditorEvent::OpenFilePicker)).await?;
    // The unmapped `f` is now native find-character input; cancel that pending command.
    engine.send(key_command(Key::Esc))?;
    engine.send(key_command(Key::Char(',')))?;
    engine.send(key_command(Key::Char('g')))?;
    wait_for_event(&mut events, |e| matches!(e, EditorEvent::ToggleHidden))
        .await
        .context("replacement binding did not fire")?;

    // Reconfiguration removes the custom `o`/`n` overrides and restores their
    // built-in behavior: `o` opens a line, and `n` repeats the last search.
    engine.set_initial_lines(vec![
        EditorLine::new("/001 one"),
        EditorLine::new("/002 two"),
    ])?;
    engine.send(key_command(Key::Char('o')))?;
    wait_for_mode(&engine, Mode::Insert).await?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    engine.send(key_command(Key::Char('k')))?;
    wait_for_cursor(&engine, |line, _| line == 0).await?;
    engine.send(key_command(Key::Char('/')))?;
    engine.send(EditorCommand::Text("two".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_cursor(&engine, |line, _| line == 2).await?;
    wait_for_event(&mut events, |e| {
        matches!(e, EditorEvent::CenterCursor { line: 2 })
    })
    .await
    .context("search after guard reinstall did not center")?;
    engine.send(key_command(Key::Char('n')))?;
    wait_for_event(&mut events, |e| {
        matches!(e, EditorEvent::CenterCursor { line: 2 })
    })
    .await
    .context("restored n mapping did not center")?;
    assert_eq!(engine.snapshot().cursor.line, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn successful_search_emits_center_cursor_for_final_match_only() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 alpha alpha"),
        EditorLine::new("/002 beta"),
        EditorLine::new("/003 alpha"),
    ])?;
    wait_for_lines(&engine, |lines| lines.len() == 3).await?;

    // Start below the first match so the wrapped search's final target is known.
    engine.send(key_command(Key::Char('j')))?;
    engine.send(key_command(Key::Char('j')))?;
    wait_for_cursor(&engine, |line, _| line == 2).await?;
    engine.send(key_command(Key::Char('/')))?;
    engine.send(EditorCommand::Text("alpha".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_cursor(&engine, |line, _| line == 0).await?;
    wait_for_event(&mut events, |e| {
        matches!(e, EditorEvent::CenterCursor { line: 0 })
    })
    .await?;
    assert_eq!(engine.snapshot().cursor.line, 0);

    // `n` selects the second same-line hit; a count then walks remaining
    // matches and wraps back to the first same-line hit.
    engine.send(key_command(Key::Char('n')))?;
    wait_for_event(&mut events, |e| {
        matches!(e, EditorEvent::CenterCursor { line: 0 })
    })
    .await?;
    assert_eq!(engine.snapshot().cursor.line, 0);
    assert!(engine.snapshot().cursor.col > 5);
    engine.send(key_command(Key::Char('2')))?;
    engine.send(key_command(Key::Char('n')))?;
    wait_for_event(&mut events, |e| {
        matches!(e, EditorEvent::CenterCursor { line: 0 })
    })
    .await?;
    assert_eq!(engine.snapshot().cursor.line, 0);
    assert_eq!(engine.snapshot().cursor.col, 5);

    // Canceling a search and ordinary movement must never emit center events.
    engine.send(key_command(Key::Char('/')))?;
    engine.send(EditorCommand::Text("beta".to_owned()))?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    assert_no_event(&mut events, |e| {
        matches!(e, EditorEvent::CenterCursor { .. })
    })
    .await?;
    engine.send(key_command(Key::Char('j')))?;
    wait_for_cursor(&engine, |line, _| line == 1).await?;
    assert_no_event(&mut events, |e| {
        matches!(e, EditorEvent::CenterCursor { .. })
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn search_state_surfaces_smartcase_and_hlsearch() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![
        EditorLine::new("/001 alpha"),
        EditorLine::new("/002 Alpha"),
    ])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    // 1. all-lowercase pattern: smartcase + ignorecase => case-insensitive.
    engine.send(key_command(Key::Char('/')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context("/ did not open the search cmdline")?;
    engine.send(EditorCommand::Text("alpha".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_search(&engine, |search| {
        search.is_some_and(|s| s.pattern == "alpha" && !s.case_sensitive)
    })
    .await
    .context("lowercase search did not surface as case-insensitive")?;
    let lower_snapshot = engine.snapshot();
    let lower = lower_snapshot
        .search
        .as_ref()
        .context("search should be Some after /alpha")?;
    assert_eq!(lower.pattern, "alpha");
    assert!(
        !lower.case_sensitive,
        "all-lowercase pattern with smartcase+ignorecase must be case-insensitive"
    );

    // 2. pattern with an uppercase char: smartcase => case-sensitive.
    engine.send(key_command(Key::Char('/')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context("/ did not open the search cmdline for uppercase search")?;
    engine.send(EditorCommand::Text("Alpha".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_search(&engine, |search| {
        search.is_some_and(|s| s.pattern == "Alpha" && s.case_sensitive)
    })
    .await
    .context("uppercase search did not surface as case-sensitive")?;
    let upper_snapshot = engine.snapshot();
    let upper = upper_snapshot
        .search
        .as_ref()
        .context("search should be Some after /Alpha")?;
    assert_eq!(upper.pattern, "Alpha");
    assert!(
        upper.case_sensitive,
        "pattern containing an uppercase char with smartcase must be case-sensitive"
    );

    // 3. `:noh` clears v:hlsearch, so the snapshot exposes no highlight.
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command cmdline for :noh")?;
    engine.send(EditorCommand::Text("noh".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_search(&engine, |search| search.is_none())
        .await
        .context(":noh did not clear the surfaced search highlight")?;
    assert!(
        engine.snapshot().search.is_none(),
        "after :noh (v:hlsearch cleared) search must be None"
    );

    // 4. Teardown.
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await?;
    engine.send(EditorCommand::Text("qa!".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::EngineCrashed { .. })
    })
    .await?;

    Ok(())
}

fn key_command(key: Key) -> EditorCommand {
    EditorCommand::Key(KeyInput {
        key,
        mods: Modifiers::default(),
    })
}

async fn wait_for(engine: &NvimEngine, predicate: impl Fn(&str) -> bool) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = engine.snapshot();
            if snapshot
                .lines
                .first()
                .is_some_and(|line| predicate(&line.text))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("snapshot update timed out"))
}

async fn wait_for_revision_after(engine: &NvimEngine, revision: u64) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if engine.snapshot().revision > revision {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("snapshot revision update timed out"))
}

async fn wait_for_mode(engine: &NvimEngine, expected: Mode) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if engine.snapshot().mode == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("snapshot mode did not become {expected:?}"))
}

async fn wait_for_search(
    engine: &NvimEngine,
    predicate: impl Fn(Option<&SearchHighlight>) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if predicate(engine.snapshot().search.as_ref()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("snapshot search state did not match predicate"))
}

async fn wait_for_event(
    events: &mut UnboundedReceiver<EditorEvent>,
    predicate: impl Fn(&EditorEvent) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = events.recv().await {
            if predicate(&event) {
                return Ok(());
            }
        }
        anyhow::bail!("editor event channel closed")
    })
    .await
    .map_err(|_| anyhow::anyhow!("editor event timed out"))?
}

async fn assert_no_event(
    events: &mut UnboundedReceiver<EditorEvent>,
    predicate: impl Fn(&EditorEvent) -> bool,
) -> anyhow::Result<()> {
    let result = tokio::time::timeout(Duration::from_millis(300), async {
        while let Some(event) = events.recv().await {
            if predicate(&event) {
                anyhow::bail!("unexpected editor event: {event:?}");
            }
        }
        Ok(())
    })
    .await;
    match result {
        Err(_) => Ok(()),
        Ok(result) => result,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn zc_emits_fold_close_without_native_fold_error() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![
        EditorLine::new("/001 directory/"),
        EditorLine::new("/002   child.txt"),
    ])?;
    wait_for(&engine, |line| line == "/001 directory/").await?;

    engine.send(key_command(Key::Char('z')))?;
    engine.send(key_command(Key::Char('c')))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::Fold {
                op: FoldOp::Close,
                line: 0
            }
        )
    })
    .await
    .context("zc did not emit Fold::Close")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn shift_indents_after_id_prefix() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![
        EditorLine::new("/001 dir/"),
        EditorLine::new("/002 \tchild.txt"),
        EditorLine::new("/003 top.txt"),
    ])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 3 && lines[2].text.as_ref() == "/003 top.txt"
    })
    .await?;

    engine.send(key_command(Key::Down))?;
    engine.send(key_command(Key::Down))?;
    wait_for_cursor(&engine, |line, _| line == 2).await?;

    engine.send(key_command(Key::Char('>')))?;
    engine.send(key_command(Key::Char('>')))?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 3 && lines[2].text.as_ref() == "/003 \ttop.txt"
    })
    .await?;

    let snapshot = engine.snapshot();
    assert_eq!(snapshot.lines[2].text.as_ref(), "/003 \ttop.txt");
    assert!(
        !snapshot.lines[2].text.starts_with('\t'),
        "the tab must be inserted after the id prefix, not before it"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn shift_dedent_at_depth_zero_is_noop() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 top.txt")])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 top.txt"
    })
    .await?;

    let revision = engine.snapshot().revision;
    engine.send(key_command(Key::Char('<')))?;
    engine.send(key_command(Key::Char('<')))?;
    wait_for_revision_after(&engine, revision).await?;

    let snapshot = engine.snapshot();
    assert_eq!(snapshot.lines.len(), 1);
    assert_eq!(snapshot.lines[0].text.as_ref(), "/001 top.txt");

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn cursor_clamps_to_name_start() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 \tname.txt")])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 \tname.txt"
    })
    .await?;

    engine.send(key_command(Key::End))?;
    wait_for_cursor(&engine, |_, col| col > 6).await?;
    engine.send(key_command(Key::Char('0')))?;
    wait_for_cursor(&engine, |line, col| line == 0 && col == 6).await?;

    let snapshot = engine.snapshot();
    assert_eq!(snapshot.cursor.line, 0);
    assert_eq!(snapshot.cursor.col, 6);

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn sort_command_completion_emits_popupmenu() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("FylerSort ".to_owned()))?;
    engine.send(key_command(Key::Tab))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::PopupmenuShow(state)
                if state.items.iter().any(|item| item.word == "date")
        )
    })
    .await
    .context(":FylerSort <Tab> did not emit popupmenu with date")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn sort_alias_with_argument_reaches_fyler_sort() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("sort date".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::ChangeSort {
                query: Some(query)
            } if query == "date"
        )
    })
    .await
    .context(":sort date did not emit ChangeSort(\"date\")")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn terminal_alias_fires_open_terminal_event() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha")])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("terminal".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::OpenTerminal { line: 0 })
    })
    .await
    .context(":terminal did not emit OpenTerminal")?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn admin_alias_fires_open_as_admin_event() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha")])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("admin".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::OpenAsAdmin { line: 0 })
    })
    .await
    .context(":admin did not emit OpenAsAdmin")?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn shortcut_alias_fires_create_shortcut_event() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha")])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("shortcut".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CreateShortcut { line: 0 })
    })
    .await
    .context(":shortcut did not emit CreateShortcut")?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn extract_alias_fires_extract_archive_event() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha.zip")])?;
    wait_for(&engine, |line| line == "/001 alpha.zip").await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("extract".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ExtractArchive { line: 0 })
    })
    .await
    .context(":extract did not emit ExtractArchive")?;
    wait_for(&engine, |line| line == "/001 alpha.zip").await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn compress_command_emits_cursor_and_explicit_range_with_destination() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 alpha"),
        EditorLine::new("/002 beta"),
        EditorLine::new("/003 gamma"),
    ])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;

    engine.send(key_command(Key::Char('j')))?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await?;
    engine.send(EditorCommand::Text("compress".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::CompressArchive { lines, destination: None } if lines == &[1]
        )
    })
    .await
    .context(":compress did not use the cursor line")?;

    engine.send(key_command(Key::Char('k')))?;
    engine.send(key_command(Key::Char('V')))?;
    engine.send(key_command(Key::Char('j')))?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await?;
    engine.send(EditorCommand::Text(
        "compress archive\\ with\\ spaces.zip".to_owned(),
    ))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::CompressArchive { lines, destination: Some(path) }
                if lines == &[0, 1] && path == "archive with spaces.zip"
        )
    })
    .await
    .context(":compress did not preserve the explicit range and escaped path")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn feedback_alias_fires_feedback_requested_event() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha")])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("feedback".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::FeedbackRequested)
    })
    .await
    .context(":feedback did not emit FeedbackRequested")?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn terminal_alias_with_argument_warns() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![EditorLine::new("/001 alpha")])?;
    wait_for(&engine, |line| line == "/001 alpha").await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("terminal git log".to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    let opened_before_warning = tokio::time::timeout(Duration::from_secs(5), async {
        let mut opened = false;
        while let Some(event) = events.recv().await {
            match event {
                EditorEvent::OpenTerminal { .. } => opened = true,
                EditorEvent::Message(message)
                    if message.kind == MessageKind::Warn
                        && message.text.contains("arguments are not supported") =>
                {
                    return Some(opened);
                }
                _ => {}
            }
        }
        None
    })
    .await
    .context(":terminal with arguments did not emit a warning")?
    .context("editor event channel closed before the warning")?;
    assert!(
        !opened_before_warning,
        "argument form must not emit OpenTerminal"
    );
    let opened = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match events.recv().await {
                Some(EditorEvent::OpenTerminal { .. }) => return true,
                Some(_) => {}
                None => return false,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(!opened, "argument form must not emit OpenTerminal");
    wait_for(&engine, |line| line == "/001 alpha").await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn sort_alias_tab_completes_and_executes() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.send(key_command(Key::Char(':')))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::CmdlineShow(_))
    })
    .await
    .context(": did not open the command line")?;
    engine.send(EditorCommand::Text("sort da".to_owned()))?;
    engine.send(key_command(Key::Tab))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::ChangeSort {
                query: Some(query)
            } if query == "date"
        )
    })
    .await
    .context(":sort da<Tab><CR> did not emit ChangeSort(\"date\")")?;

    Ok(())
}
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn failed_search_keeps_engine_responsive() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 alpha"),
        EditorLine::new("/002 beta"),
    ])?;
    wait_for_lines(&engine, |lines| lines.len() == 2).await?;

    engine.send(key_command(Key::Char('/')))?;
    for ch in ['z', 'z', 'q', 'x'] {
        engine.send(key_command(Key::Char(ch)))?;
    }
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::Message(EditorMessage {
                kind: MessageKind::Error,
                ..
            })
        )
    })
    .await
    .context("failed search did not report E486")?;
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::CenterCursor { .. })
    })
    .await?;
    engine.send(key_command(Key::Char('/')))?;
    for ch in ['z', 'z', 'q', 'x'] {
        engine.send(key_command(Key::Char(ch)))?;
    }
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::Message(EditorMessage {
                kind: MessageKind::Error,
                ..
            })
        )
    })
    .await
    .context("repeated failed search did not report E486")?;
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::CenterCursor { .. })
    })
    .await?;

    // フリーズしていなければ後続のカーソル移動がそのまま反映される。
    engine.send(key_command(Key::Char('j')))?;
    wait_for_cursor(&engine, |line, _| line == 1).await?;
    assert_eq!(engine.snapshot().mode, Mode::Normal);

    Ok(())
}
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn buffer_undo_report_is_not_surfaced_as_a_message() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, mut events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/001 alpha")])?;
    wait_for_lines(&engine, |lines| lines.len() == 1).await?;

    // 行を追加してから undo すると nvim は "N changes; before #M ..." を返す。
    engine.send(key_command(Key::Char('o')))?;
    engine.send(EditorCommand::Text("x".to_owned()))?;
    engine.send(key_command(Key::Esc))?;
    engine.send(key_command(Key::Char('u')))?;

    // undo報告(kind "undo")はメッセージとしてGUIへ送られない。
    let surfaced = tokio::time::timeout(Duration::from_millis(1200), async {
        while let Some(event) = events.recv().await {
            if let EditorEvent::Message(message) = event
                && message.text.contains("changes")
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(!surfaced, "undo report should be muted");

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn opening_a_line_preserves_the_current_indent() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    // 深さ2相当(先頭タブ2つ)の行。
    engine.set_initial_lines(vec![EditorLine::new("\t\tchild")])?;
    wait_for_lines(&engine, |lines| lines.len() == 1).await?;

    // `o` で改行し、内容を入力してからNormalへ戻す(空行だと autoindent は破棄される)。
    engine.send(key_command(Key::Char('o')))?;
    engine.send(EditorCommand::Text("x".to_owned()))?;
    engine.send(key_command(Key::Esc))?;

    // 新しい行は現在行の先頭タブを引き継ぐ(二重インデントしない)。
    wait_for_lines(&engine, |lines| {
        lines.len() == 2 && lines[1].text.as_ref() == "\t\tx"
    })
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn opening_a_line_preserves_id_prefixed_depth() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/002 \tchild")])?;
    wait_for_lines(&engine, |lines| lines.len() == 1).await?;

    engine.send(key_command(Key::Char('o')))?;
    engine.send(EditorCommand::Text("x".to_owned()))?;
    engine.send(key_command(Key::Esc))?;

    wait_for_lines(&engine, |lines| {
        lines.len() == 2
            && lines[1].text.starts_with('\t')
            && !lines[1].text.starts_with("\t\t")
            && !lines[1].text.starts_with('/')
    })
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn insert_enter_preserves_id_prefixed_depth() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/002 \tchild")])?;
    wait_for_lines(&engine, |lines| lines.len() == 1).await?;

    engine.send(key_command(Key::End))?;
    engine.send(key_command(Key::Char('a')))?;
    engine.send(key_command(Key::Enter))?;
    engine.send(EditorCommand::Text("x".to_owned()))?;
    engine.send(key_command(Key::Esc))?;

    wait_for_lines(&engine, |lines| {
        lines.len() == 2 && lines[1].text.as_ref() == "\tx" && !lines[1].text.starts_with('/')
    })
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn cursor_snaps_past_the_id_prefix_and_indent() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;
    // `/002 ` (5) + タブ1つ = name_start_col 6。
    engine.set_initial_lines(vec![EditorLine::new("/002 \tchild")])?;
    wait_for_lines(&engine, |lines| lines.len() == 1).await?;

    // 行頭(プレフィックス/インデント領域)へ移動すると name_start_col まで戻される。
    // name_start_col が例外を投げるとスナップが働かず col=0 のまま止まる。
    engine.send(key_command(Key::Char('0')))?;
    wait_for_cursor(&engine, |_line, col| col == 6).await?;

    Ok(())
}

async fn wait_for_lines(
    engine: &NvimEngine,
    predicate: impl Fn(&[EditorLine]) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = engine.snapshot();
            if predicate(&snapshot.lines) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| {
        let snapshot = engine.snapshot();
        let lines: Vec<&str> = snapshot
            .lines
            .iter()
            .map(|line| line.text.as_ref())
            .collect();
        anyhow::anyhow!("snapshot lines did not match predicate; last snapshot: {lines:?}")
    })
}

async fn wait_for_cursor(
    engine: &NvimEngine,
    predicate: impl Fn(usize, usize) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let cursor = engine.snapshot().cursor;
            if predicate(cursor.line, cursor.col) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("snapshot cursor did not match predicate"))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn select_lines_enters_linewise_visual_selection_both_directions() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![
        EditorLine::new("/001 alpha"),
        EditorLine::new("/002 beta"),
        EditorLine::new("/003 gamma"),
    ])?;
    wait_for_lines(&engine, |lines| lines.len() == 3).await?;

    // Shift+click契約: anchor=click前のカーソル行、head=click対象行。前方選択。
    engine.send(EditorCommand::SelectLines { anchor: 0, head: 2 })?;
    wait_for_mode(&engine, Mode::VisualLine).await?;
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.visual_start.map(|cursor| cursor.line), Some(0));
    assert_eq!(snapshot.cursor.line, 2);

    // 後方選択(anchor > head)も動くこと。
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    engine.send(EditorCommand::SelectLines { anchor: 2, head: 0 })?;
    wait_for_mode(&engine, Mode::VisualLine).await?;
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.visual_start.map(|cursor| cursor.line), Some(2));
    assert_eq!(snapshot.cursor.line, 0);

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn block_selection_matches_native_region_and_yank_in_both_directions() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, _events) =
        NvimEngine::start(NvimConfig::new(nvim_exe, std::env::current_dir()?)).await?;
    assert!(engine.snapshot().block_selection.is_none());
    let rows = [
        "/001 abcdef",
        "/002 日本語",
        "/003 a\tbcdef",
        "/100000\tabcdef",
        "/005 e\u{301}abc",
        "/006 x",
        "",
        "/007 abcdef",
    ];
    let boundary = |byte| BlockSelectionPoint {
        byte,
        character_end: byte,
        cell_offset: 0,
        cell_width: 1,
    };
    for reverse in [false, true] {
        engine.set_initial_lines(rows.iter().map(|line| EditorLine::new(*line)).collect())?;
        wait_for_lines(&engine, |lines| lines.len() == rows.len()).await?;
        block_ex_command(
            &engine,
            "set tabstop=8 virtualedit=block selection=inclusive",
            Mode::Normal,
        )
        .await?;
        let selection = if reverse {
            "execute \"normal! 8G8|\\<C-v>7k\""
        } else {
            "execute \"normal! gg8|\\<C-v>7j\""
        };
        block_ex_command(&engine, selection, Mode::VisualBlock).await?;
        let snapshot = engine.snapshot();
        let spans = snapshot
            .block_selection
            .as_deref()
            .context("missing block selection")?;
        assert_eq!(spans.len(), rows.len());
        assert_eq!(
            spans[0],
            BlockSelectionSpan {
                line: 0,
                start: boundary(7),
                end: boundary(8),
            }
        );
        assert_eq!(
            spans[1],
            BlockSelectionSpan {
                line: 1,
                start: boundary(8),
                end: BlockSelectionPoint {
                    byte: 8,
                    character_end: 11,
                    cell_offset: 1,
                    cell_width: 2
                },
            }
        );
        assert_eq!(
            spans[2],
            BlockSelectionSpan {
                line: 2,
                start: BlockSelectionPoint {
                    byte: 6,
                    character_end: 7,
                    cell_offset: 1,
                    cell_width: 2
                },
                end: BlockSelectionPoint {
                    byte: 6,
                    character_end: 7,
                    cell_offset: 2,
                    cell_width: 2
                },
            }
        );
        assert_eq!(
            spans[3],
            BlockSelectionSpan {
                line: 3,
                start: boundary(7),
                end: boundary(8),
            }
        );
        assert_eq!(
            spans[4],
            BlockSelectionSpan {
                line: 4,
                start: boundary(9),
                end: boundary(10),
            }
        );
        assert_eq!(
            spans[5],
            BlockSelectionSpan {
                line: 5,
                start: BlockSelectionPoint {
                    cell_offset: 1,
                    ..boundary(6)
                },
                end: BlockSelectionPoint {
                    cell_offset: 2,
                    ..boundary(6)
                },
            }
        );
        assert_eq!(
            spans[6],
            BlockSelectionSpan {
                line: 6,
                start: BlockSelectionPoint {
                    cell_offset: 7,
                    ..boundary(0)
                },
                end: BlockSelectionPoint {
                    cell_offset: 8,
                    ..boundary(0)
                },
            }
        );
        assert_eq!(snapshot.cursor.line, if reverse { 0 } else { 7 });
        assert_eq!(
            snapshot.visual_start.map(|cursor| cursor.line),
            Some(if reverse { 7 } else { 0 })
        );
        drop(snapshot);

        // Entering ':' records the native visual marks. Compare getregion and a
        // real block yank, then expose both through buffer lines, not engine internals.
        block_ex_command(
            &engine,
            "lua local r=vim.fn.getregion(vim.fn.getpos(\"'<\"),vim.fn.getpos(\"'>\"),{type=string.char(22)}); vim.cmd('normal! gv\"zy'); local y=vim.fn.getreg('z',1,true); vim.api.nvim_buf_set_lines(0,-1,-1,false,r); vim.api.nvim_buf_set_lines(0,-1,-1,false,y)",
            Mode::Normal,
        ).await?;
        wait_for_lines(&engine, |lines| lines.len() == rows.len() * 3).await?;
        let snapshot = engine.snapshot();
        let expected = ["c", " ", " ", "\t", "b", " ", " ", "c"];
        let region: Vec<_> = snapshot.lines[8..16]
            .iter()
            .map(|line| line.text.as_ref())
            .collect();
        let yank: Vec<_> = snapshot.lines[16..24]
            .iter()
            .map(|line| line.text.as_ref())
            .collect();
        assert_eq!(region, expected);
        assert_eq!(yank, expected);
        assert!(snapshot.block_selection.is_none());
    }

    engine.set_initial_lines(rows.iter().map(|line| EditorLine::new(*line)).collect())?;
    wait_for_lines(&engine, |lines| lines.len() == rows.len()).await?;
    block_ex_command(&engine, "set virtualedit=", Mode::Normal).await?;
    block_ex_command(
        &engine,
        "execute \"normal! gg8|\\<C-v>7j\"",
        Mode::VisualBlock,
    )
    .await?;
    let snapshot = engine.snapshot();
    let spans = snapshot
        .block_selection
        .as_deref()
        .context("missing block selection")?;
    assert_eq!(
        spans[5],
        BlockSelectionSpan {
            line: 5,
            start: BlockSelectionPoint {
                cell_offset: 1,
                ..boundary(6)
            },
            end: BlockSelectionPoint {
                cell_offset: 2,
                ..boundary(6)
            },
        }
    );
    assert_eq!(
        spans[6],
        BlockSelectionSpan {
            line: 6,
            start: BlockSelectionPoint {
                cell_offset: 7,
                ..boundary(0)
            },
            end: BlockSelectionPoint {
                cell_offset: 8,
                ..boundary(0)
            },
        }
    );
    drop(snapshot);
    block_ex_command(
        &engine,
        "lua local r=vim.fn.getregion(vim.fn.getpos(\"'<\"),vim.fn.getpos(\"'>\"),{type=string.char(22)}); vim.cmd('normal! gv\"zy'); local y=vim.fn.getreg('z',1,true); vim.api.nvim_buf_set_lines(0,-1,-1,false,r); vim.api.nvim_buf_set_lines(0,-1,-1,false,y)",
        Mode::Normal,
    ).await?;
    wait_for_lines(&engine, |lines| lines.len() == rows.len() * 3).await?;
    let snapshot = engine.snapshot();
    let expected = ["c", " ", " ", "\t", "b", " ", " ", "c"];
    let region: Vec<_> = snapshot.lines[8..16]
        .iter()
        .map(|line| line.text.as_ref())
        .collect();
    let yank: Vec<_> = snapshot.lines[16..24]
        .iter()
        .map(|line| line.text.as_ref())
        .collect();
    assert_eq!(region, expected);
    assert_eq!(yank, expected);
    assert!(snapshot.block_selection.is_none());

    // A complete composed character ends after its combining bytes, not after
    // just the base code point. Selection=exclusive is also read by the engine.
    engine.set_initial_lines(vec![EditorLine::new("/001 e\u{301}abc")])?;
    wait_for_lines(&engine, |lines| lines.len() == 1).await?;
    block_ex_command(
        &engine,
        "set selection=exclusive virtualedit=",
        Mode::Normal,
    )
    .await?;
    block_ex_command(
        &engine,
        "execute \"normal! gg6|\\<C-v>l\"",
        Mode::VisualBlock,
    )
    .await?;
    let snapshot = engine.snapshot();
    assert_eq!(
        snapshot.block_selection.as_deref(),
        Some(
            [BlockSelectionSpan {
                line: 0,
                start: boundary(5),
                end: boundary(8),
            }]
            .as_slice()
        )
    );
    drop(snapshot);
    block_ex_command(
        &engine,
        "lua local r=vim.fn.getregion(vim.fn.getpos(\"'<\"),vim.fn.getpos(\"'>\"),{type=string.char(22)}); vim.cmd('normal! gv\"zy'); vim.api.nvim_buf_set_lines(0,-1,-1,false,r); vim.api.nvim_buf_set_lines(0,-1,-1,false,vim.fn.getreg('z',1,true))",
        Mode::Normal,
    ).await?;
    wait_for_lines(&engine, |lines| lines.len() == 3).await?;
    let snapshot = engine.snapshot();
    assert_eq!(snapshot.lines[1].text.as_ref(), "e\u{301}");
    assert_eq!(snapshot.lines[2].text.as_ref(), "e\u{301}");
    assert!(snapshot.block_selection.is_none());
    Ok(())
}

async fn block_ex_command(engine: &NvimEngine, command: &str, mode: Mode) -> anyhow::Result<()> {
    engine.send(key_command(Key::Char(':')))?;
    wait_for_mode(engine, Mode::Cmdline).await?;
    engine.send(EditorCommand::Key(KeyInput {
        key: Key::Char('u'),
        mods: Modifiers {
            ctrl: true,
            ..Modifiers::default()
        },
    }))?;
    engine.send(EditorCommand::Text(command.to_owned()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_mode(engine, mode).await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn begin_name_edit_starts_insert_at_name_start_and_is_undoable() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    // `/001 ` (5バイト) + タブ1つ = name_start_col 6。
    engine.set_initial_lines(vec![EditorLine::new("/001 \tname.txt")])?;
    wait_for_lines(&engine, |lines| lines.len() == 1).await?;

    engine.send(EditorCommand::BeginNameEdit { line: 0 })?;
    wait_for_mode(&engine, Mode::Insert).await?;
    wait_for_cursor(&engine, |line, col| line == 0 && col == 6).await?;

    // IDプレフィックス・インデントは変更されない。
    engine.send(EditorCommand::Text("X".to_owned()))?;
    wait_for(&engine, |line| line == "/001 \tXname.txt").await?;

    // 1回のuで取り消せる(実FSは一切触れない)。
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    engine.send(key_command(Key::Char('u')))?;
    wait_for(&engine, |line| line == "/001 \tname.txt").await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn indexed_row_edit_rejects_stale_and_marks_only_the_reviewed_row() -> anyhow::Result<()> {
    use fyler_core::editor::IndexedEdit;
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| "nvim".into());
    let (engine, _events) =
        NvimEngine::start(NvimConfig::new(nvim, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 control"),
        EditorLine::new("/002 同名"),
    ])?;
    wait_for_lines(&engine, |lines| lines.len() == 2).await?;
    engine.send(EditorCommand::EditCheckedRow {
        line: 0,
        expected: "/100 wrong identity".into(),
        edit: IndexedEdit::MarkDeletion,
    })?;
    engine.send(EditorCommand::EditCheckedRow {
        line: 1,
        expected: "/002 同名".into(),
        edit: IndexedEdit::Rename,
    })?;
    wait_for_mode(&engine, Mode::Insert).await?;
    wait_for_cursor(&engine, |line, col| line == 1 && col == 5).await?;
    engine.send(EditorCommand::Text("X".into()))?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 2
            && lines[0].text.as_ref() == "/001 control"
            && lines[1].text.as_ref() == "/002 X同名"
    })
    .await?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    engine.send(EditorCommand::EditCheckedRow {
        line: 1,
        expected: "/002 X同名".into(),
        edit: IndexedEdit::MarkDeletion,
    })?;
    engine.send(EditorCommand::SetCursorLine(0))?;
    wait_for_cursor(&engine, |line, _| line == 0).await?;
    assert_eq!(engine.snapshot().lines[1].text.as_ref(), "/002 X同名");
    engine.send(EditorCommand::SetLines {
        lines: vec![
            EditorLine::new("/001 control"),
            EditorLine::new("/002 同名"),
        ],
        cursor_line: None,
    })?;
    engine.send(EditorCommand::EditCheckedRow {
        line: 1,
        expected: "/002 同名".into(),
        edit: IndexedEdit::MarkDeletion,
    })?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 control"
    })
    .await?;
    assert!(engine.snapshot().dirty);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn delete_line_removes_only_the_target_line() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    engine.set_initial_lines(vec![
        EditorLine::new("/001 alpha"),
        EditorLine::new("/002 beta"),
    ])?;
    wait_for_lines(&engine, |lines| lines.len() == 2).await?;

    engine.send(EditorCommand::DeleteLine { line: 0 })?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/002 beta"
    })
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn reconcile_redraw_does_not_pollute_undo_history() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let root = std::env::current_dir()?;
    let (engine, _events) = NvimEngine::start(NvimConfig::new(nvim_exe, root)).await?;

    // ビューA: 初回描画(プログラム的な書き込み)。
    engine.set_initial_lines(vec![EditorLine::new("/001 alpha.txt")])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 alpha.txt"
    })
    .await?;

    // ユーザー編集を模して実際にキー入力を送り、バッファをビューBへ変える。
    engine.send(key_command(Key::Char('i')))?;
    wait_for_mode(&engine, Mode::Insert).await?;
    engine.send(EditorCommand::Text("beta".to_owned()))?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 betaalpha.txt"
    })
    .await?;

    // 過剰修正でないことの確認: ユーザー自身の編集は従来どおりundoできる。
    // `u` キーはクリーンなバッファではファイル操作undoへ分岐するため、この
    // テストではネイティブundoを直接実行する `EditorCommand::Undo` を使う
    // (キー側の分岐は u_key_* テストで別途検証している)。
    engine.send(EditorCommand::Undo)?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 alpha.txt"
    })
    .await?;

    // 再びプログラム的な全行差し替え(reconcile)でビューCへ。
    engine.send(EditorCommand::SetLines {
        lines: vec![
            EditorLine::new("/001 beta.txt"),
            EditorLine::new("/002 new.txt"),
        ],
        cursor_line: None,
    })?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 2
            && lines[0].text.as_ref() == "/001 beta.txt"
            && lines[1].text.as_ref() == "/002 new.txt"
    })
    .await?;

    // 旧バグ: このreconcileがundo履歴に記録され、undoでビューCが消えて
    // 空バッファ(またはビューA/B)へ飛んでいた。
    engine.send(EditorCommand::Undo)?;

    // 変化しないことを確認するため、十分な時間待ってから固定して検証する。
    tokio::time::sleep(Duration::from_millis(300)).await;
    let snapshot = engine.snapshot();
    assert_eq!(
        snapshot.lines.len(),
        2,
        "reconcile redraw must not be undoable: expected 2 lines, got {:?}",
        snapshot.lines
    );
    assert_eq!(snapshot.lines[0].text.as_ref(), "/001 beta.txt");
    assert_eq!(snapshot.lines[1].text.as_ref(), "/002 new.txt");

    // 再描画後もundoが有効に戻っていること(= `undolevels` が復元されている)。
    // 復元漏れがあればこの編集自体がundo不能になり、下のundoでビューCへ戻らない。
    engine.send(key_command(Key::Char('i')))?;
    wait_for_mode(&engine, Mode::Insert).await?;
    engine.send(EditorCommand::Text("gamma".to_owned()))?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 2 && lines[0].text.as_ref() == "/001 gammabeta.txt"
    })
    .await?;
    engine.send(EditorCommand::Undo)?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 2
            && lines[0].text.as_ref() == "/001 beta.txt"
            && lines[1].text.as_ref() == "/002 new.txt"
    })
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn headless_grid_reports_scrolled_visible_line_range() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let nvim_exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let config = NvimConfig::new(nvim_exe, std::env::current_dir()?);
    let (engine, _events) = NvimEngine::start_with_grid(config, 30, 8).await?;
    engine.set_initial_lines(vec![EditorLine::new("/001 one-entry.txt")])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 one-entry.txt"
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let tick = engine.snapshot().changedtick;
            if engine.grid().is_some_and(|grid| {
                grid.changedtick == Some(tick) && grid.visible_lines == Some(0..1)
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("headless grid did not map the single entry at EOF")?;
    engine.set_initial_lines(
        (0..100)
            .map(|line| EditorLine::new(format!("/{line:03} entry")))
            .collect(),
    )?;
    wait_for_lines(&engine, |lines| lines.len() == 100).await?;
    engine.send(key_command(Key::Char('G')))?;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if engine.grid().is_some_and(|grid| {
                grid.visible_lines
                    .as_ref()
                    .is_some_and(|range| range.start > 0 && range.end == 100)
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("headless grid did not report the scrolled viewport")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn tab_requests_are_pane_actions_not_neovim_buffer_changes() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/001 first.txt")])?;
    wait_for_lines(&engine, |lines| {
        lines
            .first()
            .is_some_and(|line| line.text.as_ref() == "/001 first.txt")
    })
    .await?;
    engine.send(EditorCommand::Key(KeyInput {
        key: Key::Char('t'),
        mods: Modifiers {
            ctrl: true,
            ..Default::default()
        },
    }))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::PaneAction(PaneAction::TabNew))
    })
    .await?;
    for (c, action) in [('t', PaneAction::TabNext), ('T', PaneAction::TabPrevious)] {
        engine.send(key_command(Key::Char('g')))?;
        engine.send(key_command(Key::Char(c)))?;
        wait_for_event(
            &mut events,
            |event| matches!(event,EditorEvent::PaneAction(actual) if *actual==action),
        )
        .await?;
    }
    assert!(!engine.snapshot().dirty);
    assert_eq!(engine.snapshot().lines[0].text.as_ref(), "/001 first.txt");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn ime_commit_is_literal_and_delayed_result_after_escape_is_ignored() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, _events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/001 first")])?;
    wait_for_lines(&engine, |lines| {
        lines
            .first()
            .is_some_and(|l| l.text.as_ref() == "/001 first")
    })
    .await?;
    engine.send(key_command(Key::Char('A')))?;
    wait_for_mode(&engine, Mode::Insert).await?;
    engine.send(EditorCommand::ImeCommit("日本<CR>".into()))?;
    wait_for_lines(&engine, |lines| {
        lines
            .first()
            .is_some_and(|l| l.text.as_ref() == "/001 first日本<CR>")
    })
    .await?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    engine.send(EditorCommand::ImeCommit("遅延".into()))?;
    engine.send(key_command(Key::Char('A')))?;
    wait_for_mode(&engine, Mode::Insert).await?;
    engine.send(EditorCommand::ImeCommit("🌸".into()))?;
    wait_for_lines(&engine, |lines| {
        lines
            .first()
            .is_some_and(|l| l.text.as_ref() == "/001 first日本<CR>🌸")
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn preview_key_and_popup_command_only_request_read_only_views() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.send(key_command(Key::Char(' ')))?;
    wait_for_event(&mut events, |e| {
        matches!(e, EditorEvent::Preview { line: None })
    })
    .await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_mode(&engine, Mode::Cmdline).await?;
    engine.send(EditorCommand::Text("FylerPreview".into()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |e| {
        matches!(e, EditorEvent::Preview { line: None })
    })
    .await?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_mode(&engine, Mode::Cmdline).await?;
    engine.send(EditorCommand::Text("FylerExplorer".into()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |e| matches!(e, EditorEvent::ExplorerSettings)).await?;
    assert!(!engine.snapshot().dirty);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn moving_a_tab_requests_the_same_live_dirty_editor() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/001 first")])?;
    wait_for_lines(&engine, |lines| {
        lines
            .first()
            .is_some_and(|l| l.text.as_ref() == "/001 first")
    })
    .await?;
    engine.send(key_command(Key::Char('A')))?;
    wait_for_mode(&engine, Mode::Insert).await?;
    engine.send(EditorCommand::Text("★".into()))?;
    engine.send(key_command(Key::Esc))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    let tick = engine.snapshot().changedtick;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_mode(&engine, Mode::Cmdline).await?;
    engine.send(EditorCommand::Text("FylerMoveWindow".into()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |e| matches!(e, EditorEvent::MoveTabWindow)).await?;
    assert!(engine.snapshot().dirty);
    assert_eq!(engine.snapshot().changedtick, tick);
    assert_eq!(engine.snapshot().lines[0].text.as_ref(), "/001 first★");
    engine.send(key_command(Key::Char('u')))?;
    wait_for_lines(&engine, |lines| {
        lines
            .first()
            .is_some_and(|l| l.text.as_ref() == "/001 first")
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn tab_commands_preserve_unicode_names() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    for (cmd, expected) in [
        ("FylerTab name 作業 1", "tab name 作業 1"),
        ("FylerTab pin", "tab pin"),
    ] {
        engine.send(key_command(Key::Char(':')))?;
        wait_for_mode(&engine, Mode::Cmdline).await?;
        engine.send(EditorCommand::Text(cmd.into()))?;
        engine.send(key_command(Key::Enter))?;
        wait_for_event(
            &mut events,
            |e| matches!(e,EditorEvent::TabCommand{command} if command==expected),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn exact_launch_selection_does_not_capture_the_in_between_file() -> anyhow::Result<()> {
    use fyler_core::keymap::EditorAction;
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| "nvim".into());
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 a.txt"),
        EditorLine::new("/002 excluded"),
        EditorLine::new("/003 作業.txt"),
    ])?;
    wait_for_lines(&engine, |lines| lines.len() == 3).await?;
    let tick = engine.snapshot().changedtick;
    let select = || {
        engine.send(EditorCommand::SelectFiles(vec![
            (2, "作業.txt".into()),
            (0, "a.txt".into()),
        ]))
    };
    select()?;
    wait_for_cursor(&engine, |row, _| row == 2).await?;
    engine.send(key_command(Key::Char('g')))?;
    engine.send(key_command(Key::Char('c')))?;
    wait_for_event(&mut events, |event| matches!(event, EditorEvent::SelectedFiles { action: EditorAction::TransferCopy, lines, changedtick } if lines == &[0, 2] && *changedtick == tick)).await.context("sparse transfer")?;
    let copy = || {
        engine.send(EditorCommand::Key(KeyInput {
            key: Key::Char('c'),
            mods: Modifiers {
                ctrl: true,
                ..Default::default()
            },
        }))
    };
    copy()?;
    wait_for_event(&mut events, |event| matches!(event, EditorEvent::SelectedFiles { action: EditorAction::ClipboardCopy, lines, .. } if lines == &[0, 2])).await.context("sparse clipboard")?;
    engine.send(key_command(Key::Esc))?;
    copy()?;
    wait_for_event(
        &mut events,
        |event| matches!(event, EditorEvent::ClipboardCopyRequested{lines} if lines == &[2]),
    )
    .await
    .context("escape cleared sparse selection")?;
    select()?;
    engine.send(key_command(Key::Up))?;
    wait_for_cursor(&engine, |row, _| row == 1).await?;
    copy()?;
    wait_for_event(
        &mut events,
        |event| matches!(event, EditorEvent::ClipboardCopyRequested{lines} if lines == &[1]),
    )
    .await
    .context("movement cleared sparse selection")?;
    assert!(!engine.snapshot().dirty);
    assert_eq!(engine.snapshot().changedtick, tick);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn filter_command_passes_conditions_without_mutating_the_buffer() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| "nvim".into());
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    engine.set_initial_lines(vec![EditorLine::new("/001 日本語.txt")])?;
    wait_for(&engine, |line| line.contains("日本語")).await?;
    for (cmd, expected) in [
        ("Filter ext:txt,rs size:>1KB", "ext:txt,rs size:>1KB"),
        ("FylerFilter", ""),
    ] {
        engine.send(key_command(Key::Char(':')))?;
        engine.send(EditorCommand::Text(cmd.into()))?;
        engine.send(key_command(Key::Enter))?;
        wait_for_event(
            &mut events,
            |e| matches!(e,EditorEvent::Filter(q) if q==expected),
        )
        .await?;
    }
    assert!(!engine.snapshot().dirty);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Neovim; exercises the actual GPUI line-grid protocol without a native window"]
async fn grid_marks_use_the_exact_files_not_visual_highlight() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let fixture = std::env::temp_dir().join("fyler-quiet-grid-fixture");
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| "nvim".into());
    let (engine, _events) =
        NvimEngine::start_with_grid(NvimConfig::new(exe, fixture), 40, 8).await?;
    engine.set_initial_lines(vec![
        EditorLine::new("/001 a.txt"),
        EditorLine::new("/002 neighbor.txt"),
        EditorLine::new("/003 確認.txt"),
    ])?;
    wait_for_lines(&engine, |lines| lines.len() == 3).await?;
    let tick = engine.snapshot().changedtick;
    let select = || {
        engine.send(EditorCommand::SelectFiles(vec![
            (2, "確認.txt".into()),
            (0, "a.txt".into()),
        ]))
    };
    let until_render = |marked| {
        let engine = engine.clone();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if let Some(grid) = engine.grid()
                        && grid.changedtick == Some(tick)
                        && grid
                            .visible_lines
                            .as_ref()
                            .is_some_and(|lines| lines.start == 0 && lines.end >= 3)
                        && grid.visible_listed_marks(tick).is_some() == marked
                    {
                        return grid;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
        }
    };
    select()?;
    let grid = until_render(true)
        .await
        .context("exact-file marks not painted")?;
    let marks = grid.visible_listed_marks(tick).unwrap();
    assert!(marks.contains(0) && marks.contains(2));
    assert!(!marks.contains(1) && !marks.contains(3));
    assert!(grid.visible_listed_marks(tick + 1).is_none());
    for (row, filename) in [(0, "a.txt"), (2, "確認.txt")] {
        let drawn: String = grid.rows[row]
            .iter()
            .map(|cell| cell.text.as_ref())
            .collect();
        assert_eq!(drawn.trim_matches(' '), filename);
    }
    // A marked line is still drawn with the ordinary Neovim cell colors;
    // the GPUI palette now owns the distinct role without touching Vim Visual.
    assert_eq!(
        grid.colors(grid.rows[0][0].highlight),
        grid.colors(grid.rows[1][0].highlight)
    );
    assert_eq!(
        grid.colors(grid.rows[2][0].highlight),
        grid.colors(grid.rows[1][0].highlight)
    );

    engine.send(key_command(Key::Esc))?;
    until_render(false)
        .await
        .context("Esc left stale mark geometry")?;
    engine.send(key_command(Key::Char(':')))?;
    wait_for_mode(&engine, Mode::Cmdline).await?;
    engine.send(EditorCommand::Text("highlight Visual guibg=#345678".into()))?;
    engine.send(key_command(Key::Enter))?;
    wait_for_mode(&engine, Mode::Normal).await?;
    select()?;
    until_render(true)
        .await
        .context("could not reselect exact items")?;
    engine.send(key_command(Key::Char('V')))?;
    wait_for_mode(&engine, Mode::VisualLine).await?;
    until_render(false)
        .await
        .context("Vim Visual inherited sparse marks")?;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(grid) = engine.grid()
                && grid
                    .rows
                    .iter()
                    .flatten()
                    .any(|cell| grid.colors(cell.highlight).background == Some(0x345678))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .context("Vim Visual lost its native highlight")?;
    assert!(!engine.snapshot().dirty);
    assert_eq!(engine.snapshot().changedtick, tick);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Neovim; GPUI fold indentation fixture"]
async fn grid_fold_draws_saved_child_indent_without_changing_buffer_tabs() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let fixture = std::env::temp_dir().join("fyler-grid-fold-fixture");
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| "nvim".into());
    let (engine, mut events) =
        NvimEngine::start_with_grid(NvimConfig::new(exe, fixture), 48, 12).await?;
    let directory = EditorLine::new("/001 src/");
    engine.set_initial_lines(vec![directory.clone()])?;
    wait_for_lines(&engine, |lines| {
        lines.len() == 1 && lines[0].text.as_ref() == "/001 src/"
    })
    .await?;
    // Enter is the default activate operation on the real listing buffer,
    // not a GUI shortcut. The runtime toggles directories and opens files.
    engine.send(key_command(Key::Enter))?;
    wait_for_event(&mut events, |event| {
        matches!(event, EditorEvent::ActivateLine { line: 0 })
    })
    .await?;
    engine.send(key_command(Key::Char('z')))?;
    engine.send(key_command(Key::Char('a')))?;
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            EditorEvent::Fold {
                op: fyler_core::editor::FoldOp::Toggle,
                line: 0
            }
        )
    })
    .await?;
    let expected = vec![
        directory.clone(),
        EditorLine::new("/002 	確認/"),
        EditorLine::new("/6543 		 file.txt"),
        EditorLine::new("/7 peer.txt"),
    ];
    engine.send(EditorCommand::SetLines {
        lines: expected.clone(),
        cursor_line: Some(0),
    })?;
    wait_for_lines(&engine, |lines| lines == expected).await?;
    let tick = engine.snapshot().changedtick;
    let grid = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(grid) = engine.grid()
                && grid.changedtick == Some(tick)
                && grid
                    .visible_lines
                    .as_ref()
                    .is_some_and(|range| range.end >= 4)
            {
                break grid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await?;
    // Even with multi-byte names and another identifier width, native
    // indent starts with verified 8-cell blocks and literal spaces stay in the name.
    for (row, whitespace, name) in [
        (0, 0, "src/"),
        (1, 8, "確認/"),
        (2, 17, "file.txt"),
        (3, 0, "peer.txt"),
    ] {
        let drawn: String = grid.rows[row]
            .iter()
            .map(|cell| cell.text.as_ref())
            .collect();
        assert_eq!(
            drawn.len() - drawn.trim_start_matches(' ').len(),
            whitespace
        );
        assert_eq!(drawn.trim(), name);
    }
    assert_eq!(engine.snapshot().lines.as_ref(), expected);
    assert!(!engine.snapshot().dirty);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn listing_wheel_scrolls_only_its_pane_and_keeps_edit_context() -> anyhow::Result<()> {
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let fixture = std::env::temp_dir().join("fyler-listing-wheel-fixture");
    let (left, _left_events) =
        NvimEngine::start_with_grid(NvimConfig::new(exe.clone(), fixture.clone()), 40, 8).await?;
    let (right, _right_events) =
        NvimEngine::start_with_grid(NvimConfig::new(exe, fixture), 40, 8).await?;
    let entries = (1..=40)
        .map(|i| EditorLine::new(format!("/{i:03} 行-{i:02}.txt")))
        .collect::<Vec<_>>();
    for pane in [&left, &right] {
        // A deliberate remapping of Neovim's native keys must not fire.
        for command in ["nnoremap <C-e> x", "nnoremap <C-y> dd"] {
            pane.send(key_command(Key::Char(':')))?;
            pane.send(EditorCommand::Text(command.into()))?;
            pane.send(key_command(Key::Enter))?;
        }
        pane.set_initial_lines(entries.clone())?;
        wait_for_lines(pane, |lines| lines == entries).await?;
    }

    async fn wait_top(pane: &NvimEngine, expected: usize) -> anyhow::Result<()> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(grid) = pane.grid()
                    && grid.changedtick == Some(pane.snapshot().changedtick)
                    && grid
                        .visible_lines
                        .as_ref()
                        .is_some_and(|view| view.start == expected)
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| {
            format!(
                "wanted top row {expected}, got {:?}",
                pane.grid().and_then(|grid| grid.visible_lines.clone())
            )
        })
    }

    wait_top(&left, 0).await?;
    wait_top(&right, 0).await?;
    let baseline = left.snapshot();
    let other = right.snapshot();
    let other_view = right.grid().unwrap().visible_lines.clone();
    left.send(EditorCommand::ScrollViewport { lines: 3 })?;
    wait_top(&left, 3).await?;
    left.send(EditorCommand::ScrollViewport { lines: -2 })?;
    wait_top(&left, 1).await?;
    assert_eq!(right.snapshot().cursor, other.cursor);
    assert_eq!(right.grid().unwrap().visible_lines, other_view);

    left.send(EditorCommand::SetCursorLine(6))?;
    wait_for_cursor(&left, |line, _| line == 6).await?;
    left.send(key_command(Key::Char('i')))?;
    wait_for_mode(&left, Mode::Insert).await?;
    let inserted = left.snapshot();
    left.send(EditorCommand::ScrollViewport { lines: 2 })?;
    wait_top(&left, 3).await?;
    assert_eq!(left.snapshot().mode, Mode::Insert);
    assert_eq!(left.snapshot().cursor, inserted.cursor);
    left.send(key_command(Key::Esc))?;
    wait_for_mode(&left, Mode::Normal).await?;
    left.send(key_command(Key::Char('V')))?;
    left.send(key_command(Key::Char('j')))?;
    wait_for_mode(&left, Mode::VisualLine).await?;
    wait_for_cursor(&left, |line, _| line == 7).await?;
    let selected = left.snapshot();
    left.send(EditorCommand::ScrollViewport { lines: -2 })?;
    wait_top(&left, 1).await?;
    assert_eq!(left.snapshot().mode, Mode::VisualLine);
    assert_eq!(left.snapshot().cursor, selected.cursor);
    assert_eq!(left.snapshot().visual_start, selected.visual_start);
    left.send(key_command(Key::Esc))?;
    wait_for_mode(&left, Mode::Normal).await?;

    left.send(key_command(Key::Char(':')))?;
    wait_for_mode(&left, Mode::Cmdline).await?;
    left.send(EditorCommand::ScrollViewport { lines: 20 })?;
    left.send(key_command(Key::Esc))?;
    wait_for_mode(&left, Mode::Normal).await?;
    wait_top(&left, 1).await?;

    // ext_messages/cmdline leave the entire measured grid to the listing.
    // An unusually short split can request fewer than the old 4-row minimum.
    left.send(EditorCommand::ResizeGrid {
        columns: 40,
        rows: 2,
    })?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(grid) = left.grid()
                && grid.rows.len() == 2
                && grid
                    .visible_lines
                    .as_ref()
                    .is_some_and(|view| view.len() >= 2)
                && grid
                    .rows
                    .iter()
                    .all(|row| row.first().is_some_and(|cell| cell.text.as_ref() == "行"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("a resized short split uses both rows for files")?;
    assert_eq!(right.grid().unwrap().rows.len(), 8);
    let after = left.snapshot();
    assert_eq!(after.lines, baseline.lines);
    assert_eq!(after.changedtick, baseline.changedtick);
    assert!(!after.dirty);
    Ok(())
}
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a compatible nvim executable"]
async fn listing_yanks_copy_only_unnamed_text_without_touching_host_clipboard() -> anyhow::Result<()>
{
    let _serial = NVIM_TEST_SERIAL.lock().await;
    let exe = std::env::var_os("FYLER_NVIM_EXE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("nvim"));
    let (engine, mut events) =
        NvimEngine::start(NvimConfig::new(exe, std::env::current_dir()?)).await?;
    let entries = vec![
        EditorLine::new("/001 alpha.txt"),
        EditorLine::new("/002 beta.txt"),
        EditorLine::new("/003 gamma.txt"),
    ];
    engine.set_initial_lines(entries.clone())?;
    wait_for_lines(&engine, |lines| lines == entries).await?;

    // Both an operator motion and yy use native Vim semantics and report only
    // the unnamed register's text through the app clipboard event.
    for key in [Key::Char('y'), Key::Char('$')] {
        engine.send(key_command(key))?;
    }
    wait_for_event(
        &mut events,
        |event| matches!(event, EditorEvent::YankText(text) if text == "alpha.txt"),
    )
    .await
    .context("y$")?;
    for key in [Key::Char('y'), Key::Char('y')] {
        engine.send(key_command(key))?;
    }
    wait_for_event(
        &mut events,
        |event| matches!(event, EditorEvent::YankText(text) if text == "alpha.txt"),
    )
    .await
    .context("yy")?;

    // Explicit registers remain native Vim-only and are not redirected to
    // the system clipboard.
    for key in [
        Key::Char('"'),
        Key::Char('a'),
        Key::Char('y'),
        Key::Char('$'),
    ] {
        engine.send(key_command(key))?;
    }
    assert_no_event(&mut events, |event| {
        matches!(event, EditorEvent::YankText(_))
    })
    .await?;

    // Visual-line yank copies the selected listing text as well.
    for key in [Key::Char('j'), Key::Char('V'), Key::Char('y')] {
        engine.send(key_command(key))?;
    }
    wait_for_event(
        &mut events,
        |event| matches!(event, EditorEvent::YankText(text) if text == "beta.txt"),
    )
    .await
    .context("visual line yank")?;
    Ok(())
}
