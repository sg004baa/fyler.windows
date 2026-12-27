//! Insert caret blink state is independent of the platform timer and UI.
use fyler_core::PaneId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub pane: PaneId,
    pub revision: u64,
    pub cell: (usize, usize),
}

#[derive(Default)]
pub(crate) struct Blink {
    target: Option<Target>,
    visible: bool,
}

impl Blink {
    /// A different owning pane, editor revision, or cell restarts visible.
    pub fn update(&mut self, target: Option<Target>) -> bool {
        if self.target == target {
            return false;
        }
        self.target = target;
        self.visible = target.is_some();
        true
    }

    pub fn restart(&mut self) -> bool {
        self.visible = self.target.is_some();
        self.visible
    }

    pub fn tick(&mut self) -> bool {
        if self.target.is_none() {
            return false;
        }
        self.visible = !self.visible;
        true
    }

    pub fn visible_in(&self, pane: PaneId) -> bool {
        self.visible && self.target.is_some_and(|target| target.pane == pane)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_caret_only_blinks_in_its_owner_and_resets_on_edit_move_and_focus() {
        let pane = PaneId::new(1);
        let other = PaneId::new(2);
        let mut cursor = Target {
            pane,
            revision: 0,
            cell: (0, 1),
        };
        let mut blink = Blink::default();
        assert!(!blink.tick());
        assert!(blink.update(Some(cursor)));
        assert!(blink.visible_in(pane) && !blink.visible_in(other));
        assert!(blink.tick());
        assert!(!blink.visible_in(pane));
        assert!(!blink.update(Some(cursor)));
        assert!(blink.restart() && blink.visible_in(pane));

        for change in [
            Target {
                revision: 1,
                ..cursor
            },
            Target {
                revision: 1,
                cell: (3, 4),
                ..cursor
            },
            Target {
                pane: other,
                revision: 1,
                cell: (3, 4),
            },
        ] {
            assert!(blink.tick());
            assert!(blink.update(Some(change)));
            assert!(blink.visible_in(change.pane));
            cursor = change;
        }
        assert!(blink.visible_in(cursor.pane));
        assert!(blink.update(None));
        assert!(!blink.tick() && !blink.restart() && !blink.visible_in(pane));
        assert!(blink.update(Some(cursor)) && blink.visible_in(other));
    }
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires compatible Neovim"]
    async fn real_insert_input_advances_the_blink_target_at_the_native_cell() -> anyhow::Result<()>
    {
        use anyhow::Context;
        use fyler_core::{
            EditorCommand, EditorEngine, EditorLine,
            editor::{Key, KeyInput, Mode},
        };
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::time::Duration;
        let exe = std::env::var_os("FYLER_NVIM_EXE").context("FYLER_NVIM_EXE")?;
        let (engine, _events) = NvimEngine::start_with_grid(
            NvimConfig::new(exe.into(), std::env::current_dir()?),
            40,
            8,
        )
        .await?;
        engine.set_initial_lines(vec![EditorLine::new("/1 \t日本語.txt")])?;
        let pane = PaneId::new(1);
        let frame = |mode, suffix: &'static str| {
            let engine = engine.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(4), async {
                    loop {
                        let snapshot = engine.snapshot();
                        if snapshot.mode == mode
                            && snapshot
                                .lines
                                .first()
                                .is_some_and(|line| line.text.ends_with(suffix))
                            && let Some(grid) = engine.grid()
                            && grid.changedtick == Some(snapshot.changedtick)
                        {
                            break Target {
                                pane,
                                revision: snapshot.revision,
                                cell: grid.cursor,
                            };
                        }
                        engine.acknowledge_grid_update();
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .context("wait for mode and native grid cursor")
            }
        };
        let key = |key| {
            EditorCommand::Key(KeyInput {
                key,
                mods: Default::default(),
            })
        };
        frame(Mode::Normal, "日本語.txt").await?;
        engine.send(key(Key::Char('A')))?;
        let initial = frame(Mode::Insert, "日本語.txt").await?;
        assert!(initial.cell.1 >= 8 + 3 * 2);
        let mut blink = Blink::default();
        assert!(blink.update(Some(initial)) && blink.tick() && !blink.visible_in(pane));
        engine.send(key(Key::Char('x')))?;
        let next = frame(Mode::Insert, "日本語.txtx").await?;
        assert_eq!(next.cell, (initial.cell.0, initial.cell.1 + 1));
        assert!(blink.update(Some(next)) && blink.visible_in(pane));
        engine.send(key(Key::Esc))?;
        frame(Mode::Normal, "日本語.txtx").await?;
        assert!(blink.update(None) && !blink.tick());
        Ok(())
    }
}
