//! Shared read-only popup and panel; one worker request and one decoded image.
use super::WorkspaceWindow;
use crate::preview::{Lease, Target};
use fyler_fsops::preview::{Document, Header};
use fyler_gui::app::GuiAction;
use gpui::{
    AnyElement, Context, Keystroke, RenderImage, ScrollHandle, Window, div, img, prelude::*, px,
    relative, rgb,
};
use std::{path::PathBuf, sync::Arc, time::Duration};

enum Content {
    Text {
        label: String,
        lines: Vec<String>,
    },
    Bitmap {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
        pages: u32,
    },
    Unavailable,
}
impl Content {
    fn from_doc(doc: Document) -> Option<Self> {
        match doc.header {
            Header::Text { encoding, partial } => {
                let body = String::from_utf8(doc.data).ok()?;
                let lines: Vec<_> = body
                    .lines()
                    .take(400)
                    .map(|line| line.chars().take(500).collect::<String>())
                    .collect();
                let truncated = partial
                    || body.lines().count() > lines.len()
                    || body.lines().any(|s| s.chars().count() > 500);
                Some(Self::Text {
                    label: format!("{}{}", encoding, if truncated { " · partial" } else { "" }),
                    lines,
                })
            }
            Header::Bitmap {
                width,
                height,
                pages,
            } => {
                let frame = image::Frame::new(image::RgbaImage::from_raw(width, height, doc.data)?);
                let image = Arc::new(RenderImage::new([frame]));
                Some(Self::Bitmap {
                    image,
                    width,
                    height,
                    pages,
                })
            }
        }
    }
}

#[derive(Default)]
pub(super) struct View {
    pub side: bool,
    pub popup: bool,
    pub focused: bool,
    pub fixed: Option<Target>,
    lease: Lease,
    content: Option<Content>,
    page: u32,
    rotation: u8,
    zoom: i8,
    pub width: i8,
    reload: bool,
    waiting: bool,
    scroll: ScrollHandle,
}
impl View {
    fn clear(&mut self, window: &mut Window) {
        if let Some(Content::Bitmap { image, .. }) = self.content.take() {
            let _ = window.drop_image(image);
        }
    }
    pub fn key(&mut self, stroke: &Keystroke) -> bool {
        if !self.focused {
            return false;
        }
        let mut pos = self.scroll.offset();
        let pages = match &self.content {
            Some(Content::Bitmap { pages, .. }) => *pages,
            _ => 0,
        };
        match stroke.key.as_str() {
            "escape" | "q" => {
                self.popup = false;
                self.focused = false;
                self.fixed = None;
            }
            "j" | "down" => pos.y -= px(60.),
            "k" | "up" => pos.y += px(60.),
            "h" | "left" => pos.x += px(60.),
            "l" | "right" => pos.x -= px(60.),
            "+" | "=" => self.zoom = (self.zoom + 1).min(8),
            "-" => self.zoom = (self.zoom - 1).max(-3),
            "0" => {
                self.zoom = 0;
                pos = Default::default();
            }
            "[" => self.width = (self.width - 1).max(-3),
            "]" => self.width = (self.width + 1).min(4),
            "r" if pages == 0 => {
                self.rotation = (self.rotation + 1) % 4;
                self.reload = true;
            }
            "pagedown" | "n" if self.page + 1 < pages => {
                self.page += 1;
                self.reload = true;
                pos = Default::default();
            }
            "pageup" | "p" if self.page > 0 => {
                self.page -= 1;
                self.reload = true;
                pos = Default::default();
            }
            _ => {}
        }
        self.scroll.set_offset(pos);
        true
    }

    fn render(&self, cx: &mut Context<WorkspaceWindow>) -> AnyElement {
        let mut title = if self.focused {
            "Preview · Esc back"
        } else {
            "Preview · click or :FylerPreview focus"
        }
        .to_owned();
        let mut body = div()
            .id("preview-content")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .track_scroll(&self.scroll);
        match &self.content {
            Some(Content::Bitmap {
                image,
                width,
                height,
                pages,
            }) => {
                if *pages > 0 {
                    title.push_str(&format!(" · PDF {}/{}", self.page + 1, pages));
                }
                let factor = 1.25_f32.powi(i32::from(self.zoom));
                let w = (if self.popup {
                    740.
                } else {
                    320. + f32::from(self.width) * 32.
                }) * factor;
                body = body.child(
                    img(image.clone())
                        .w(px(w))
                        .h(px(w * *height as f32 / *width as f32)),
                );
            }
            Some(Content::Text { label, lines }) => {
                title.push_str(&format!(" · {label}"));
                body = body
                    .font_family("Consolas")
                    .text_size(px(14. + f32::from(self.zoom)))
                    .children(lines.iter().enumerate().map(|(i, line)| {
                        let s = line.trim_start();
                        let color = if s.starts_with(['#', ';']) || s.starts_with("//") {
                            0x89bd92
                        } else if [
                            "pub ",
                            "fn ",
                            "let ",
                            "class ",
                            "def ",
                            "import ",
                            "use ",
                            "const ",
                            "return ",
                            "function ",
                            "async ",
                        ]
                        .iter()
                        .any(|p| s.starts_with(p))
                        {
                            0x99cffe
                        } else if s.starts_with(['"', '[']) {
                            0xeac48c
                        } else {
                            0xe5edf3
                        };
                        div()
                            .text_color(rgb(color))
                            .child(format!("{:>3}  {}", i + 1, line))
                    }));
            }
            Some(Content::Unavailable) => {
                body = body.child("Unavailable · access, format, safety or timeout")
            }
            None if self.lease.target.is_none() => {
                body = body.child("Select a file in a clean, online pane.")
            }
            None => body = body.child("Reading…"),
        }
        let panel = div()
            .id("preview-panel")
            .occlude()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .bg(rgb(0x18242e))
            .text_color(rgb(0xe5edf3))
            .border_1()
            .border_color(rgb(if self.focused { 0x77afdb } else { 0x405365 }))
            .on_click(cx.listener(|this, _, _, cx| {
                this.preview.focused = true;
                cx.notify();
                cx.stop_propagation();
            }))
            .child(div().text_size(px(13.)).child(title))
            .child(body)
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(0xa6bbce))
                    .child("hjkl pan · +/- zoom · r rotate · n/p PDF · [ ] width"),
            );
        if self.popup {
            div()
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(panel.w(relative(0.8)).h(relative(0.85)))
                .into_any_element()
        } else {
            panel
                .w(px(352. + 32. * f32::from(self.width)))
                .max_w(relative(0.6))
                .h_full()
                .flex_none()
                .into_any_element()
        }
    }
}
impl WorkspaceWindow {
    pub(super) fn draw_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let visible = self.preview.side || self.preview.popup;
        let current = if visible && window.is_window_active() && !self.dialogs.is_open() {
            if let Some(fixed) = &self.preview.fixed {
                self.workspace
                    .preview_target(Some(fixed.line))
                    .filter(|target| target == fixed)
            } else {
                self.workspace.preview_target(None)
            }
        } else {
            None
        };
        let view = &mut self.preview;
        if view.lease.target != current {
            view.zoom = 0;
            view.rotation = 0;
            view.page = 0;
            view.scroll.set_offset(Default::default());
        }
        if view.lease.change(current, std::mem::take(&mut view.reload)) {
            view.clear(window);
            if let Some(Target {
                pane,
                revision,
                line,
                ..
            }) = view.lease.target.clone()
            {
                let request = view.lease.serial;
                let weak = cx.entity().downgrade();
                window
                    .spawn(cx, async move |cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(150))
                            .await;
                        let _ = cx.update(|_, cx| {
                            weak.update(cx, |this, _| {
                                if this.preview.lease.current(request) {
                                    this.send(GuiAction::ResolvePreview {
                                        pane_id: pane,
                                        request,
                                        revision,
                                        line,
                                    });
                                }
                            })
                        });
                    })
                    .detach();
            }
        }
        visible.then(|| view.render(cx))
    }

    pub(super) fn preview_source(
        &mut self,
        request: u64,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = &mut self.preview;
        if !view.lease.current(request) {
            return;
        }
        let Some(path) = path else {
            view.clear(window);
            view.waiting = false;
            view.content = Some(Content::Unavailable);
            cx.notify();
            return;
        };
        let cancel = view.lease.cancel.clone();
        let page = view.page;
        let rotation = view.rotation;
        let weak = cx.entity().downgrade();
        window
            .spawn(cx, async move |cx| {
                let doc =
                    cx.background_executor()
                        .spawn(async move {
                            crate::shell_host::preview(path, page, rotation, &cancel).ok()
                        })
                        .await;
                let received = cx.update(|window, cx| {
                    weak.update(cx, |this, cx| {
                        if !this.preview.lease.current(request) {
                            return false;
                        }
                        this.preview.clear(window);
                        this.preview.waiting = false;
                        let result = doc.and_then(Content::from_doc);
                        let ok = result.is_some();
                        this.preview.content = Some(result.unwrap_or(Content::Unavailable));
                        cx.notify();
                        ok
                    })
                });
                if matches!(received, Ok(Ok(true))) {
                    // Refresh before expiry. Clear if the fresh worker is delayed,
                    // even if a watcher missed a permission/content change.
                    cx.background_executor()
                        .timer(Duration::from_millis(2500))
                        .await;
                    let _ = cx.update(|_, cx| {
                        weak.update(cx, |this, _| {
                            let lease = &mut this.preview.lease;
                            if lease.current(request)
                                && let Some(Target {
                                    pane,
                                    revision,
                                    line,
                                    ..
                                }) = lease.target.clone()
                            {
                                lease.change(lease.target.clone(), true);
                                let next = lease.serial;
                                this.preview.waiting = true;
                                this.send(GuiAction::ResolvePreview {
                                    pane_id: pane,
                                    request: next,
                                    revision,
                                    line,
                                });
                            }
                        })
                    });
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    let _ = cx.update(|window, cx| {
                        weak.update(cx, |this, cx| {
                            if this.preview.lease.current(request.wrapping_add(1))
                                && this.preview.waiting
                            {
                                this.preview.clear(window);
                                cx.notify();
                            }
                        })
                    });
                }
            })
            .detach();
    }
}
