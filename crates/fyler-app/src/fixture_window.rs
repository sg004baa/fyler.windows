//! GPUI entry point for accepting the generated, single-file rename workflow.

use std::{
    process::{Command, Stdio},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, bail, ensure};
use fyler_core::{
    BaselineEntry, BaselineTree, EditContext, EditorCommand, EditorEngine, EditorEvent, EditorLine,
    EntryId, EntryKind, FsOperation, PaneId, TreePath,
    editor::{Key, KeyInput, Modifiers},
    grammar::format_id_prefix,
    grid::Grid,
    operation_host::{
        Action, ApprovedRequest, FixtureIdentity, FixtureName, Job, JobState, Observation, Plan,
        Reply, Request, VERSION,
    },
};
use fyler_engine_nvim::{NvimConfig, NvimEngine};
use gpui::{
    App, Application, Bounds, Context, FocusHandle, KeyDownEvent, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, rgb, size,
};
use tokio::{
    runtime::{Handle, Runtime},
    sync::mpsc::UnboundedReceiver,
};

use crate::operation_host::{fixture_root, request};

const ENTRY: EntryId = EntryId(1);
const HOST_ARG: &str = "--internal-fixture-host";

struct Pane {
    id: PaneId,
    generation: u64,
    engine: Arc<NvimEngine>,
    focus: FocusHandle,
    command: String,
    crashed: bool,
}

struct FixtureWindow {
    runtime: Handle,
    panes: [Pane; 2],
    fixture: Fixture,
    confirmation: Option<Plan>,
    active: Option<ApprovedRequest>,
    checking: bool,
    status: String,
}

struct Fixture {
    identity: FixtureIdentity,
    original: Observation,
    renamed: Observation,
    history: Vec<Job>,
    recovery_issue: Option<String>,
}

impl Fixture {
    fn open(reply: Reply) -> anyhow::Result<Self> {
        match reply {
            Reply::Fixture {
                identity,
                original,
                renamed,
                history,
                recovery_issue,
            } => Ok(Self {
                identity,
                original,
                renamed,
                history,
                recovery_issue,
            }),
            Reply::Rejected(reason) => bail!("{reason}"),
            _ => bail!("unexpected fixture inspection reply"),
        }
    }

    fn name(&self) -> Option<FixtureName> {
        match (self.original, self.renamed) {
            (Observation::Fixture, _) => Some(FixtureName::Original),
            (_, Observation::Fixture) => Some(FixtureName::Renamed),
            _ => None,
        }
    }

    fn unresolved(&self) -> bool {
        self.recovery_issue.is_some()
            || self.name().is_none()
            || self
                .history
                .iter()
                .any(|job| job.state == JobState::Unresolved)
    }

    fn version(&self) -> u64 {
        self.history
            .iter()
            .filter(|job| job.state == JobState::Completed)
            .count() as u64
            + 1
    }

    fn undo_target(&self) -> Option<u64> {
        let latest = self
            .history
            .iter()
            .rev()
            .find(|job| job.state == JobState::Completed)?;
        (latest.request.plan.action == Action::Rename).then_some(latest.request.id)
    }

    fn restore_edit(&self) -> bool {
        self.name() == Some(FixtureName::Original)
            && self.history.last().is_some_and(|job| {
                job.state == JobState::Unapplied && job.request.plan.action == Action::Rename
            })
    }
}

fn fixture_line(name: FixtureName) -> EditorLine {
    EditorLine::new(format!(
        "{}{name}",
        format_id_prefix(ENTRY),
        name = name.as_str()
    ))
}

impl FixtureWindow {
    fn editor_event(
        &mut self,
        index: usize,
        generation: u64,
        event: EditorEvent,
        cx: &mut Context<Self>,
    ) {
        if self.panes[index].generation != generation {
            return;
        }
        match event {
            EditorEvent::GridUpdated => self.panes[index].engine.acknowledge_grid_update(),
            EditorEvent::SnapshotUpdated => self.panes[index].engine.acknowledge_snapshot_update(),
            EditorEvent::CmdlineShow(state) => {
                self.panes[index].command = format!("{}{}", state.prompt, state.content)
            }
            EditorEvent::CmdlineHide => self.panes[index].command.clear(),
            EditorEvent::EngineCrashed { reason } => {
                self.panes[index].crashed = true;
                if index == 0 {
                    self.confirmation = None;
                }
                self.status = format!("Pane {} stopped: {reason}", self.panes[index].id);
            }
            EditorEvent::CommitRequested { changedtick, lines } if index == 0 => {
                if let Err(error) = self.propose_rename(changedtick, &lines) {
                    self.status = error.to_string();
                }
            }
            EditorEvent::UndoRequested if index == 0 => {
                self.stage_undo(self.panes[0].engine.snapshot().changedtick)
            }
            EditorEvent::UndoStageRequested { changedtick } if index == 0 => {
                self.stage_undo(changedtick)
            }
            EditorEvent::CommitRequested { .. }
            | EditorEvent::UndoRequested
            | EditorEvent::UndoStageRequested { .. } => {
                self.status = "Scratch pane edits stay in Neovim.".into();
            }
            _ => return,
        }
        cx.notify();
    }

    fn can_plan(&self) -> bool {
        self.active.is_none()
            && self.confirmation.is_none()
            && !self.fixture.unresolved()
            && !self.panes[0].crashed
    }

    fn propose_rename(&mut self, changedtick: u64, lines: &[EditorLine]) -> anyhow::Result<()> {
        ensure!(self.can_plan(), "The fixture is busy or needs recovery.");
        let mut baseline = BaselineTree::new(fixture_root()?);
        let source = self.fixture.name().context("The fixture is missing.")?;
        baseline.insert(BaselineEntry {
            id: ENTRY,
            path: TreePath::parse(source.as_str()),
            kind: EntryKind::File,
        });
        let operations = fyler_pipeline::projection::plan_visible_edit(
            &baseline,
            lines,
            &EditContext::default(),
            &[ENTRY].into_iter().collect(),
            &Default::default(),
        )
        .map_err(|errors| anyhow::anyhow!("{errors:?}"))?;
        if operations.is_empty() {
            self.status = "No file changes.".into();
            return Ok(());
        }
        let (target, action) = match source {
            FixtureName::Original => (FixtureName::Renamed, Action::Rename),
            FixtureName::Renamed => (
                FixtureName::Original,
                Action::Undo {
                    rename_id: self
                        .fixture
                        .undo_target()
                        .context("No recorded rename to undo")?,
                },
            ),
        };
        let from = TreePath::parse(source.as_str());
        let to = TreePath::parse(target.as_str());
        ensure!(
            operations.ops
                == [FsOperation::Move {
                    id: ENTRY,
                    from,
                    to
                }],
            "This fixture accepts only the exact recorded a.txt ↔ b.txt rename."
        );
        self.propose(action, changedtick);
        Ok(())
    }

    fn stage_undo(&mut self, changedtick: u64) {
        let pane = &self.panes[0];
        if self.can_plan() && !pane.engine.snapshot().dirty && self.fixture.undo_target().is_some()
        {
            match pane.engine.send(EditorCommand::StageUndo {
                changedtick,
                expected: vec![fixture_line(FixtureName::Renamed)],
                edited: vec![fixture_line(FixtureName::Original)],
            }) {
                Ok(()) => self.status = "Undo staged. Save with :w to review.".into(),
                Err(error) => self.status = error.to_string(),
            }
        }
    }

    fn propose(&mut self, action: Action, changedtick: u64) {
        let pane = &self.panes[0];
        self.confirmation = Some(Plan {
            version: VERSION,
            pane: pane.id.get(),
            engine_generation: pane.generation,
            baseline_version: self.fixture.version(),
            changedtick,
            entry: ENTRY.0,
            identity: self.fixture.identity.clone(),
            action,
        });
    }

    fn approve(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.confirmation.take() else {
            return;
        };
        let pane = &self.panes[0];
        if pane.crashed
            || plan.engine_generation != pane.generation
            || plan.changedtick != pane.engine.snapshot().changedtick
            || plan.baseline_version != self.fixture.version()
        {
            self.status = "The buffer or baseline changed. Save again to review a new plan.".into();
            cx.notify();
            return;
        }
        let approval = ApprovedRequest {
            id: self.fixture.history.len() as u64 + 1,
            plan,
        };
        self.active = Some(approval.clone());
        self.status = format!("Waiting for request {} to stop…", approval.id);
        self.check_request(approval, true, cx);
    }

    fn check_request(&mut self, approval: ApprovedRequest, submit: bool, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        let engine = self.panes[0].engine.clone();
        let task = self.runtime.spawn(async move {
            if submit {
                let lock = tokio::time::timeout(
                    Duration::from_secs(3),
                    engine.lock_for_commit(approval.plan.changedtick),
                )
                .await;
                let refusal = match lock {
                    Ok(Ok(true)) => None,
                    Ok(Ok(false)) => Some("The edit changed. Review the save again.".into()),
                    Ok(Err(error)) => Some(format!("Could not lock the edit: {error}")),
                    Err(_) => Some("Neovim did not confirm the edit revision.".into()),
                };
                if let Some(reason) = refusal {
                    return Ok((None, connect().await?, reason));
                }
                match request(Request::Submit(approval.clone())).await {
                    Ok(Reply::Rejected(reason)) => return Ok((None, connect().await?, reason)),
                    Ok(Reply::Status(Some(job))) => ensure!(
                        job.request == approval,
                        "request ID was used for a different plan"
                    ),
                    // The only retry is a status inquiry. Even a lost reply must never resubmit.
                    _ => {}
                }
            } else {
                let _ = connect().await;
            }
            loop {
                let mut reply = request(Request::Status(approval.id)).await?;
                if reply == Reply::Status(None) {
                    // Fence off a late Submit before enabling another edit or closing.
                    reply = request(Request::Withdraw(approval.clone())).await?;
                }
                match reply {
                    Reply::Status(Some(job))
                        if matches!(job.state, JobState::Accepted | JobState::Running) =>
                    {
                        ensure!(
                            job.request == approval,
                            "request ID was used for a different plan"
                        );
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Reply::Status(Some(job)) => {
                        ensure!(
                            job.request == approval,
                            "request ID was used for a different plan"
                        );
                        let message =
                            format!("Request {} · {:?} {}", approval.id, job.state, job.detail);
                        return Ok((Some(job.state), connect().await?, message));
                    }
                    Reply::Rejected(error) => bail!("{error}"),
                    _ => bail!("unexpected status reply"),
                }
            }
        });
        cx.spawn(async move |view, cx| {
            let result = task
                .await
                .context("fixture Client stopped")
                .and_then(|result| result);
            let _ = view.update(cx, |this, cx| {
                this.checking = false;
                match result {
                    Ok((state, fixture, message)) => {
                        if state == Some(JobState::Completed)
                            && let Some(name) = fixture.name()
                        {
                            let _ = this.panes[0].engine.send(EditorCommand::SetLines {
                                lines: vec![fixture_line(name)],
                                cursor_line: Some(0),
                            });
                        }
                        this.fixture = fixture;
                        this.active = None;
                        let _ = this.panes[0]
                            .engine
                            .send(EditorCommand::SetModifiable(true));
                        this.status = message;
                    }
                    Err(error) => {
                        this.status =
                            format!("Request state unavailable. Reconnect to check it. {error}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.active.is_some() {
            self.status =
                "Wait for the Host to confirm the request has stopped before closing.".into();
            cx.notify();
            return false;
        }
        true
    }

    fn key(
        &mut self,
        index: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let stroke = &event.keystroke;
        if stroke.key == "f6" {
            window.focus(&self.panes[1 - index].focus, cx);
        } else if index == 0 && self.confirmation.is_some() {
            match stroke.key.as_str() {
                "escape" => {
                    self.confirmation = None;
                    self.status = "Cancelled. The buffer is still editable.".into();
                }
                "enter" => self.approve(cx),
                _ => {}
            }
        } else if index == 0 && (self.active.is_some() || self.fixture.unresolved()) {
            return;
        } else if let Some(command) = editor_key(stroke) {
            if let Err(error) = self.panes[index].engine.send(command) {
                self.status = error.to_string();
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }
}

fn editor_key(stroke: &gpui::Keystroke) -> Option<EditorCommand> {
    let mods = Modifiers {
        ctrl: stroke.modifiers.control,
        alt: stroke.modifiers.alt,
        shift: stroke.modifiers.shift,
    };
    let key = match stroke.key.as_str() {
        "enter" => Key::Enter,
        "escape" => Key::Esc,
        "backspace" => Key::Backspace,
        "tab" => Key::Tab,
        "delete" => Key::Delete,
        "left" => Key::Left,
        "right" => Key::Right,
        "up" => Key::Up,
        "down" => Key::Down,
        "home" => Key::Home,
        "end" => Key::End,
        key => {
            let text = stroke
                .key_char
                .as_deref()
                .filter(|text| !text.is_empty())
                .unwrap_or(key);
            let mut chars = text.chars();
            let first = chars.next()?;
            if chars.next().is_some() {
                return stroke.key_char.clone().map(EditorCommand::Text);
            }
            Key::Char(first)
        }
    };
    Some(EditorCommand::Key(KeyInput { key, mods }))
}

fn button(label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(label)
        .px_3()
        .py_2()
        .rounded_md()
        .bg(rgb(0x2c4254))
        .hover(|style| style.bg(rgb(0x39586f)))
        .cursor_pointer()
        .child(label)
}

fn render_grid(grid: &Grid, focused: bool) -> impl IntoElement {
    div()
        .font_family("Consolas")
        .text_size(px(15.))
        .overflow_hidden()
        .children(grid.rows.iter().enumerate().map(|(y, row)| {
            div()
                .flex()
                .h(px(20.))
                .children(row.iter().enumerate().map(|(x, cell)| {
                    let colors = grid.colors(cell.highlight);
                    let mut text = colors.foreground.unwrap_or(0xecf3fa);
                    let mut surface = colors.background.unwrap_or(0x16232d);
                    if colors.reverse ^ (focused && grid.cursor == (y, x)) {
                        std::mem::swap(&mut text, &mut surface);
                    }
                    div()
                        .flex_none()
                        .w(px(9.))
                        .h_full()
                        .bg(rgb(surface))
                        .text_color(rgb(text))
                        .child(cell.text.to_string())
                }))
        }))
}

impl Render for FixtureWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panes = self
            .panes
            .iter()
            .enumerate()
            .map(|(index, pane)| {
                let snapshot = pane.engine.snapshot();
                let grid = pane
                    .engine
                    .grid()
                    .expect("fixture panes are started with an attached grid");
                let focused = pane.focus.is_focused(window);
                let dirty = snapshot.dirty;
                div()
                    .id(("pane", index))
                    .track_focus(&pane.focus)
                    .flex_1()
                    .min_w_0()
                    .border_1()
                    .border_color(rgb(if focused { 0x77afdb } else { 0x425568 }))
                    .rounded_md()
                    .bg(rgb(0x16232d))
                    .p_3()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.panes[index].focus, cx)
                    }))
                    .on_key_down(cx.listener(move |this, event, window, cx| {
                        this.key(index, event, window, cx)
                    }))
                    .child(div().text_color(rgb(0x9cddff)).child(if index == 0 {
                        "Files"
                    } else {
                        "Scratch"
                    }))
                    .child(div().mt_3().child(render_grid(&grid, focused)))
                    .child(div().mt_3().text_color(rgb(0xb8c9d8)).child(
                        if pane.command.is_empty() {
                            format!(
                                "{:?} · {}",
                                snapshot.mode,
                                if dirty { "Dirty" } else { "Clean" }
                            )
                        } else {
                            pane.command.clone()
                        },
                    ))
            })
            .collect::<Vec<_>>();
        let mut controls = div().flex().flex_wrap().gap_2().items_center();
        if let Some(plan) = &self.confirmation {
            let (from, to) = plan.action.names();
            controls = controls
                .child(format!("Confirm {} → {}", from.as_str(), to.as_str()))
                .child(
                    button("Approve · Enter")
                        .on_click(cx.listener(|this, _, _, cx| this.approve(cx))),
                )
                .child(
                    button("Cancel · Esc").on_click(cx.listener(|this, _, _, cx| {
                        this.confirmation = None;
                        this.status = "Cancelled. The buffer is still editable.".into();
                        cx.notify();
                    })),
                );
        } else if let Some(active) = &self.active {
            let id = active.id;
            controls = controls.child(button("Request stop").on_click(cx.listener(
                move |this, _, _, _| {
                    this.runtime.spawn(async move {
                        let _ = request(Request::Cancel(id)).await;
                    });
                },
            )));
            if !self.checking {
                let active = active.clone();
                controls = controls.child(button("Reconnect").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.check_request(active.clone(), false, cx);
                    },
                )));
            }
        } else if self.can_plan()
            && self.fixture.undo_target().is_some()
            && !self.panes[0].engine.snapshot().dirty
        {
            controls = controls.child(button("Stage undo").on_click(cx.listener(
                |this, _, window, cx| {
                    window.focus(&this.panes[0].focus, cx);
                    this.stage_undo(this.panes[0].engine.snapshot().changedtick);
                    cx.notify();
                },
            )));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(rgb(0x101a23))
            .text_color(rgb(0xecf3fa))
            .child(div().text_xl().child("fyler · Rename fixture"))
            .child(
                div()
                    .text_color(rgb(0xb8c9d8))
                    .child("Files uses Vim. Save with :w. Switch panes with F6."),
            )
            .child(div().flex().gap_3().children(panes))
            .child(controls)
            .child(div().text_color(rgb(0xc8d9e8)).child(self.status.clone()))
    }
}

async fn connect() -> anyhow::Result<Fixture> {
    if let Ok(reply) = request(Request::Inspect).await {
        return Fixture::open(reply);
    }
    let mut child = Command::new(std::env::current_exe()?)
        .arg(HOST_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(reply) = request(Request::Inspect).await {
            return Fixture::open(reply);
        }
        if let Some(status) = child.try_wait()? {
            bail!("fixture Host exited ({status}). See fyler-startup-error.log.");
        }
    }
    bail!("could not connect to fixture Host");
}

pub(super) fn run() -> anyhow::Result<()> {
    let runtime = Runtime::new()?;
    let fixture = runtime.block_on(connect())?;
    let config = NvimConfig::new(crate::nvim_locate::resolve().path, fixture_root()?);
    let (files, file_events) =
        runtime.block_on(NvimEngine::start_with_grid(config.clone(), 38, 8))?;
    let (scratch, scratch_events) = runtime.block_on(NvimEngine::start_with_grid(config, 38, 8))?;
    if let Some(name) = fixture.name() {
        files.set_initial_lines(vec![fixture_line(name)])?;
    }
    // Restore the unexecuted edit as a real buffer edit, retaining Neovim's modified state.
    if fixture.restore_edit() {
        for key in [
            Key::Char('0'),
            Key::Char('f'),
            Key::Char('a'),
            Key::Char('r'),
            Key::Char('b'),
        ] {
            files.send(EditorCommand::Key(KeyInput {
                key,
                mods: Modifiers::default(),
            }))?;
        }
    }
    scratch.set_initial_lines(vec![EditorLine::new("Edit here while Files is waiting.")])?;
    let platform = gpui_windows::WindowsPlatform::new(false)?;
    let runtime_handle = runtime.handle().clone();
    Application::with_platform(Rc::new(platform)).run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(800.), px(480.)), cx);
        let status = if let Some(reason) = &fixture.recovery_issue {
            format!("Recovery required. {reason}")
        } else if fixture.unresolved() {
            "Recovery required. The fixture is locked.".to_owned()
        } else {
            "Ready".to_owned()
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("fyler · Rename fixture".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        if let Err(error) = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| FixtureWindow {
                runtime: runtime_handle,
                panes: [files, scratch]
                    .into_iter()
                    .enumerate()
                    .map(|(index, engine)| Pane {
                        id: PaneId::new(index as u64 + 1),
                        generation: 1,
                        engine,
                        focus: cx.focus_handle(),
                        command: String::new(),
                        crashed: false,
                    })
                    .collect::<Vec<_>>()
                    .try_into()
                    .ok()
                    .expect("two panes"),
                fixture,
                confirmation: None,
                active: None,
                checking: false,
                status,
            });
            view.update(cx, |this, cx| window.focus(&this.panes[0].focus, cx));
            let close = view.downgrade();
            window.on_window_should_close(cx, move |_, cx| {
                close.update(cx, |this, cx| this.close(cx)).unwrap_or(true)
            });
            view.update(cx, |this, cx| {
                watch_editor(0, this.panes[0].generation, file_events, cx);
                watch_editor(1, this.panes[1].generation, scratch_events, cx);
            });
            view
        }) {
            crate::report_startup_error(&error);
            cx.quit();
        }
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    // Keep the runtime alive until the final shutdown request is actually sent.
    let _ = runtime.block_on(request(Request::Shutdown));
    Ok(())
}

fn watch_editor(
    index: usize,
    generation: u64,
    mut events: UnboundedReceiver<EditorEvent>,
    cx: &mut Context<FixtureWindow>,
) {
    cx.spawn(async move |view, cx| {
        while let Some(event) = events.recv().await {
            if view
                .update(cx, |this, cx| {
                    this.editor_event(index, generation, event, cx)
                })
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}
