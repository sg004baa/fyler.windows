use gpui::{
    App, Application, Bounds, Context, ElementInputHandler, EntityInputHandler, FocusHandle,
    KeyDownEvent, Pixels, UTF16Selection, Window, WindowBounds, WindowOptions, canvas, div,
    prelude::*, px, rgb, size, uniform_list,
};
use phase0_grid::{
    CELL_WIDTH, Editor, FONT, FONT_FAMILY, FONT_SIZE, ROW_HEIGHT, SCRIPT, fixture, key, literal, ms,
};
use std::{
    borrow::Cow,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

struct View {
    focus: FocusHandle,
    editor: Editor,
    entries: Vec<String>,
    marked: String,
    selection: Range<usize>,
    list: bool,
    start: Instant,
    rendered: u64,
    draw_count: u64,
    status: String,
    drag_origin: Option<gpui::Point<Pixels>>,
    tab_window: gpui::WindowId,
    show_menu: bool,
    list_smoke: bool,
    show_sidebar: bool,
    show_preview: bool,
    selected_file: Option<usize>,
}

impl EntityInputHandler for View {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text: Vec<_> = self.marked.encode_utf16().collect();
        let range = range.start.min(text.len())..range.end.min(text.len());
        let fragment = String::from_utf16_lossy(text.get(range.clone())?);
        *actual = Some(range);
        Some(fragment)
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selection.clone(),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.marked.is_empty()).then(|| 0..self.marked.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked.clear();
        self.selection = 0..0;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.window_handle().window_id() == self.tab_window {
            self.editor.input(&literal(text));
        }
        self.unmark_text(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = text.to_owned();
        let end = self.marked.encode_utf16().count();
        self.selection = selected.unwrap_or(end..end);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: gpui::Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl View {
    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        if window.window_handle().window_id() == self.tab_window && self.marked.is_empty() {
            let keys = key(&stroke.key, stroke.modifiers.control, stroke.modifiers.alt);
            if !keys.is_empty() {
                self.editor.input(&keys);
                cx.stop_propagation();
            }
        }
    }
}

impl Render for View {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let current = window.window_handle().window_id();
        if !cx
            .windows()
            .iter()
            .any(|handle| handle.window_id() == self.tab_window)
        {
            self.tab_window = current;
            self.rendered = 0;
        }
        let header = div()
            .flex()
            .flex_wrap()
            .gap_3()
            .child(
                div()
                    .id("second-window")
                    .child("Open second window")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if cx.windows().len() < 2 {
                            let view = cx.entity();
                            let bounds = Bounds::centered(None, size(px(720.0), px(480.0)), cx);
                            if let Err(error) = cx.open_window(
                                WindowOptions {
                                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                                    titlebar: Some(gpui::TitlebarOptions {
                                        title: Some("Phase 0 · GPUI · second window".into()),
                                        ..Default::default()
                                    }),
                                    ..Default::default()
                                },
                                |_, _| view,
                            ) {
                                this.status = error.to_string();
                                cx.notify();
                            }
                        }
                    })),
            )
            .when(current != self.tab_window, |header| {
                header.child(
                    div()
                        .id("move-tab")
                        .child("Move tab here")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.unmark_text(window, cx);
                            this.tab_window = window.window_handle().window_id();
                            this.rendered = 0;
                            window.focus(&this.focus, cx);
                            println!(
                                "move_tab,pane=fixture,nvim_pid={},window={:?},scale={}",
                                this.editor.pid(),
                                this.tab_window,
                                window.scale_factor()
                            );
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .id("display-menu")
                    .child("Display")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_menu = !this.show_menu;
                        cx.notify();
                    })),
            )
            .p_2()
            .child(div().id("editor").child("Neovim").on_click(cx.listener(
                |this, _, window, cx| {
                    this.list = false;
                    window.focus(&this.focus, cx);
                    cx.notify();
                },
            )))
            .child(
                div()
                    .id("files")
                    .child(format!("Files ({})", self.entries.len()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.list = true;
                        this.marked.clear();
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("run-input")
                    .child("Run input sequence")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.list = false;
                        window.focus(&this.focus, cx);
                        cx.notify();
                        let timer = cx.background_executor().clone();
                        cx.spawn(async move |view, cx| {
                            for keys in SCRIPT {
                                if view.update(cx, |this, _| this.editor.input(keys)).is_err() {
                                    break;
                                }
                                timer.timer(Duration::from_millis(200)).await;
                            }
                        })
                        .detach();
                    })),
            );
        #[cfg(windows)]
        let header =
            header.children(phase0_grid::native::ACTIONS.iter().map(|&(action, label)| {
                div()
                    .id(label)
                    .child(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.status = phase0_grid::native::perform(window, action);
                        cx.notify();
                    }))
            }));
        #[cfg(windows)]
        let header = header.child(
            div()
                .id("drag-source")
                .child("Drag fixture file")
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, _, _| {
                        this.drag_origin = Some(event.position);
                    }),
                )
                .on_mouse_up(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, _| {
                        this.drag_origin = None;
                    }),
                )
                .on_mouse_move(
                    cx.listener(|this, event: &gpui::MouseMoveEvent, window, cx| {
                        if event.pressed_button != Some(gpui::MouseButton::Left) {
                            this.drag_origin = None;
                        } else if this.drag_origin.is_some_and(|start| {
                            (event.position.x - start.x).abs() >= px(4.0)
                                || (event.position.y - start.y).abs() >= px(4.0)
                        }) {
                            this.drag_origin = None;
                            this.status = phase0_grid::native::drag_out(window);
                            cx.notify();
                        }
                    }),
                ),
        );
        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x202124))
            .text_color(rgb(0xe5e5e5))
            .font_family(FONT_FAMILY)
            .text_size(px(FONT_SIZE))
            .child(header)
            .when(!self.status.is_empty(), |root| {
                root.child(self.status.clone())
            })
            .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                #[cfg(windows)]
                {
                    this.status = phase0_grid::native::transfer_drop(paths.paths());
                }
                cx.notify();
            }));
        let root = root.when(self.show_menu, |root| {
            root.child(
                div()
                    .flex()
                    .child(
                        div()
                            .id("sidebar-toggle")
                            .child("Sidebar")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_sidebar = !this.show_sidebar;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("preview-toggle")
                            .child("Preview")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_preview = !this.show_preview;
                                cx.notify();
                            })),
                    )
                    .gap_3()
                    .p_2()
                    .bg(rgb(0x34363a))
                    .child(div().id("menu-grid").child("Neovim").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.list = false;
                            this.show_menu = false;
                            cx.notify();
                        },
                    )))
                    .child(div().id("menu-files").child("Files").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.list = true;
                            this.show_menu = false;
                            cx.notify();
                        },
                    ))),
            )
        });
        if current != self.tab_window {
            return root;
        }
        let wide = window.viewport_size().width >= px(880.0);
        let workspace = div().flex().flex_1().min_h_0();
        let workspace = workspace.when(wide && self.show_sidebar, |workspace| {
            workspace.child(
                div()
                    .w(px(136.0))
                    .flex_none()
                    .p_2()
                    .child(
                        div()
                            .id("sidebar-editor")
                            .child("Neovim")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.list = false;
                                window.focus(&this.focus, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("sidebar-files")
                            .child("Files")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.list = true;
                                cx.notify();
                            })),
                    ),
            )
        });
        let preview = self
            .selected_file
            .and_then(|index| self.entries.get(index))
            .cloned();
        let with_preview = |workspace: gpui::Div| {
            workspace.when(wide && self.show_preview, |workspace| {
                workspace.child(
                    div()
                        .w(px(180.0))
                        .flex_none()
                        .px_2()
                        .child("Preview")
                        .children(preview),
                )
            })
        };
        if self.list {
            return root.child(with_preview(
                workspace.child(
                    uniform_list(
                        "entries",
                        self.entries.len(),
                        cx.processor(|this, range: Range<usize>, window, cx| {
                            if this.list_smoke {
                                println!(
                                    "list_visible,{},{},{},{:.3}",
                                    range.start,
                                    range.end,
                                    this.entries.len(),
                                    ms(this.start)
                                );
                                if range.end > range.start + 1 {
                                    this.list_smoke = false;
                                    window.on_next_frame(|_, app| app.quit());
                                }
                            }
                            range
                                .map(|i| {
                                    div()
                                        .id(i)
                                        .h(px(ROW_HEIGHT))
                                        .child(this.entries[i].clone())
                                        .when(this.selected_file == Some(i), |row| {
                                            row.bg(rgb(0x34363a))
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.selected_file = Some(i);
                                            cx.notify();
                                        }))
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .flex_1(),
                ),
            ));
        }
        let grid = self.editor.snapshot();
        let mut editor = div()
            .relative()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key));
        if let Some(error) = &grid.error {
            editor = editor.child(error.clone());
        }
        for (row, cells) in grid.cells.iter().enumerate() {
            let mut line = div().flex().h(px(ROW_HEIGHT));
            for (col, cell) in cells.iter().enumerate() {
                let colors = grid.colors(cell.hl, (row, col) == grid.cursor);
                line = line.child(
                    div()
                        .w(px(CELL_WIDTH))
                        .h_full()
                        .flex_none()
                        .bg(rgb(colors.background))
                        .text_color(rgb(colors.foreground))
                        .child(cell.text.clone()),
                );
            }
            editor = editor.child(line);
        }
        let (row, col) = grid.cursor;
        let input = cx.entity();
        let handle = self.focus.clone();
        editor = editor.child(
            div()
                .absolute()
                .left(px(col as f32 * CELL_WIDTH))
                .top(px(row as f32 * ROW_HEIGHT))
                .when(!self.marked.is_empty(), |layer| {
                    layer
                        .bg(rgb(0xb8dfff))
                        .text_color(rgb(0x000000))
                        .child(self.marked.clone())
                })
                .child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, cx| {
                            window.handle_input(
                                &handle,
                                ElementInputHandler::new(bounds, input),
                                cx,
                            );
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(CELL_WIDTH))
                    .h(px(ROW_HEIGHT)),
                ),
        );
        self.draw_count += 1;
        if self.rendered != grid.flushes {
            let draw_count = self.draw_count;
            let start = self.start;
            let flush = grid.flushes;
            editor = editor.child(
                canvas(
                    |_, _, _| (),
                    move |_, (), _, _| {
                        println!("grid_painted,{flush},{:.3},{draw_count}", ms(start));
                    },
                )
                .absolute()
                .w(px(1.0))
                .h(px(1.0)),
            );
            self.rendered = flush;
        }
        if grid.flushes != 0 && window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        root.child(with_preview(workspace.child(editor.flex_1().min_w_0())))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    let entries = fixture()?;
    let platform = gpui_windows::WindowsPlatform::new(false)?;
    Application::with_platform(Rc::new(platform)).run(move |cx: &mut App| {
        cx.text_system()
            .add_fonts(vec![Cow::Borrowed(FONT)])
            .expect("fixture font");
        let bounds = Bounds::centered(None, size(px(720.0), px(480.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Phase 0 · GPUI".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let (send, receive) = async_channel::bounded(1);
                let editor = Editor::launch(start, move || {
                    let _ = send.try_send(());
                })
                .expect("start Neovim");
                let list_smoke = std::env::var("FYLER_PHASE0_GUI_SMOKE").as_deref() == Ok("list");
                let view = cx.new(|cx| View {
                    focus: cx.focus_handle(),
                    editor,
                    entries,
                    marked: String::new(),
                    selection: 0..0,
                    list: list_smoke,
                    start,
                    rendered: 0,
                    draw_count: 0,
                    status: String::new(),
                    drag_origin: None,
                    tab_window: window.window_handle().window_id(),
                    show_menu: false,
                    list_smoke,
                    show_sidebar: true,
                    show_preview: true,
                    selected_file: None,
                });
                view.update(cx, |view, cx| window.focus(&view.focus, cx));
                view.update(cx, |_, cx| {
                    cx.spawn(async move |view, cx| {
                        if std::env::var("FYLER_PHASE0_GUI_SMOKE").as_deref() == Ok("1") {
                            while receive.recv().await.is_ok() {
                                let ready = view
                                    .update(cx, |this, cx| {
                                        cx.notify();
                                        this.editor.snapshot().flushes > 0
                                    })
                                    .unwrap_or(false);
                                if ready {
                                    break;
                                }
                            }
                            let timer = cx.background_executor().clone();
                            for keys in SCRIPT {
                                timer.timer(Duration::from_millis(200)).await;
                                if view
                                    .update(cx, |this, cx| {
                                        this.editor.input(keys);
                                        cx.notify();
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            timer.timer(Duration::from_millis(200)).await;
                            let _ = view.update(cx, |_, cx| cx.notify());
                            timer.timer(Duration::from_millis(300)).await;
                            let _ = cx.update(|app| app.quit());
                            return;
                        }
                        while receive.recv().await.is_ok() {
                            if view.update(cx, |_, cx| cx.notify()).is_err() {
                                break;
                            }
                        }
                    })
                    .detach();
                });
                view
            },
        )
        .expect("open GPUI window");
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}
