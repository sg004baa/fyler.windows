//! Shared read-only popup and panel; one worker request and at most three page textures.
use super::{
    WorkspaceWindow,
    components::{self, Tone},
};
use crate::preview::syntax::Style;
use crate::preview::{BrowseCursor, BrowseDirection, Freshness, Lease, Target};
use fyler_fsops::preview::{Document, Header};
use fyler_gui::app::{GuiAction, PreviewAddress};
use gpui::{
    AnyElement, Context, HighlightStyle, Keystroke, RenderImage, ScrollHandle, StyledText, Window,
    div, img, prelude::*, px, relative, rgb,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

struct Page {
    index: u32,
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
}
struct TextLine {
    text: String,
    colors: Vec<(std::ops::Range<usize>, Style)>,
}
impl TextLine {
    fn draw(&self, index: usize) -> AnyElement {
        let prefix = format!("{:>3}  ", index + 1);
        let offset = prefix.len();
        let colors = self.colors.iter().map(|(range, style)| {
            let color = match style {
                Style::Comment => 0x89bd92,
                Style::Keyword => 0x99cffe,
                Style::String => 0xeac48c,
                Style::Number => 0xc9a9fa,
            };
            (
                range.start + offset..range.end + offset,
                HighlightStyle {
                    color: Some(rgb(color).into()),
                    ..Default::default()
                },
            )
        });
        div()
            .child(StyledText::new(prefix + &self.text).with_highlights(colors))
            .into_any_element()
    }
}
enum Content {
    Pdf {
        pages: u32,
        strip: Vec<Page>,
    },
    Text {
        label: String,
        lines: Vec<TextLine>,
    },
    Bitmap {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
    },
    Unavailable,
}
impl Content {
    fn matches_bitmap(&self, doc: &Document) -> bool {
        let Self::Bitmap {
            image,
            width,
            height,
        } = self
        else {
            return false;
        };
        let Header::Bitmap {
            width: next_width,
            height: next_height,
        } = doc.header
        else {
            return false;
        };
        *width == next_width
            && *height == next_height
            && image.as_bytes(0) == Some(doc.data.as_slice())
    }

    fn from_doc(doc: Document) -> Option<Self> {
        doc.validate().ok()?;
        match doc.header {
            Header::Pdf { page, pages, sizes } => {
                let mut bytes = doc.data.as_slice();
                let mut strip = Vec::with_capacity(sizes.len());
                for (i, (width, height)) in sizes.into_iter().enumerate() {
                    let (raw, rest) = bytes.split_at((width * height * 4) as usize);
                    bytes = rest;
                    let frame =
                        image::Frame::new(image::RgbaImage::from_raw(width, height, raw.to_vec())?);
                    strip.push(Page {
                        index: page.saturating_sub(1) + i as u32,
                        image: Arc::new(RenderImage::new([frame])),
                        width,
                        height,
                    });
                }
                Some(Self::Pdf { pages, strip })
            }
            Header::Text {
                encoding,
                partial,
                syntax,
            } => {
                let body = String::from_utf8(doc.data).ok()?;
                let lines: Vec<_> = body
                    .lines()
                    .take(400)
                    .map(|line| {
                        let text = line.chars().take(500).collect::<String>();
                        TextLine {
                            colors: crate::preview::syntax::highlights(&text, syntax),
                            text,
                        }
                    })
                    .collect();
                let truncated = partial
                    || body.lines().count() > lines.len()
                    || body.lines().any(|s| s.chars().count() > 500);
                Some(Self::Text {
                    label: format!("{}{}", encoding, if truncated { " · partial" } else { "" }),
                    lines,
                })
            }
            Header::Bitmap { width, height } => {
                let frame = image::Frame::new(image::RgbaImage::from_raw(width, height, doc.data)?);
                let image = Arc::new(RenderImage::new([frame]));
                Some(Self::Bitmap {
                    image,
                    width,
                    height,
                })
            }
        }
    }
}

/// Compact validated text/image/PDF preview for secondary result views.
pub(super) struct Snapshot(Content, Option<(u32, u32)>);
impl Snapshot {
    pub fn from_doc(doc: Document) -> Option<Self> {
        let pdf = match doc.header {
            Header::Pdf { page, pages, .. } => Some((page, pages)),
            _ => None,
        };
        Content::from_doc(doc).map(|content| Self(content, pdf))
    }
    pub fn pdf_position(&self) -> Option<(u32, u32)> {
        self.1
    }
    pub fn draw(&self) -> AnyElement {
        let image = |frame: &Arc<RenderImage>, width: u32, height: u32| {
            let w = (width as f32).min(680.);
            img(frame.clone())
                .w(px(w))
                .h(px(w * height as f32 / width as f32))
                .into_any_element()
        };
        match &self.0 {
            Content::Text { label, lines } => div()
                .child(label.clone())
                .font_family("Consolas")
                .children(lines.iter().enumerate().map(|(i, line)| line.draw(i)))
                .into_any_element(),
            Content::Bitmap {
                image: frame,
                width,
                height,
            } => image(frame, *width, *height),
            Content::Pdf { pages, strip } => {
                let current = self.pdf_position().map_or(1, |(page, _)| page);
                div()
                    .child(format!("PDF page {current} of {pages}"))
                    .children(
                        strip
                            .iter()
                            .find(|page| page.index.saturating_add(1) == current)
                            .map(|page| image(&page.image, page.width, page.height)),
                    )
                    .into_any_element()
            }
            Content::Unavailable => div().child("Preview unavailable").into_any_element(),
        }
    }
    pub fn clear(self, window: &mut Window) {
        match self.0 {
            Content::Bitmap { image, .. } => {
                let _ = window.drop_image(image);
            }
            Content::Pdf { strip, .. } => {
                for page in strip {
                    let _ = window.drop_image(page.image);
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
pub(super) struct View {
    pub side: bool,
    pub popup: bool,
    pub focused: bool,
    fixed: Option<Target>,
    browse_cursor: Option<BrowseCursor>,
    lease: Lease,
    content: Option<Content>,
    page: u32,
    rotation: u8,
    zoom: i8,
    pub width: i8,
    reload: bool,
    displayed: Option<Freshness>,
    jump: String,
    anchor: bool,
    scroll: ScrollHandle,
}
impl View {
    pub(super) fn open_popup(&mut self, fixed: Option<Target>) {
        self.fixed = fixed;
        self.browse_cursor = None;
        self.popup = true;
        self.focused = true;
    }

    fn clear(&mut self, window: &mut Window) {
        self.displayed = None;
        match self.content.take() {
            Some(Content::Bitmap { image, .. }) => {
                let _ = window.drop_image(image);
            }
            Some(Content::Pdf { strip, .. }) => {
                for page in strip {
                    let _ = window.drop_image(page.image);
                }
            }
            _ => (),
        }
    }

    fn dimensions(&self) -> (f32, f32, f32) {
        let bounds = self.scroll.bounds().size;
        let viewport: f32 = bounds.height.into();
        let measured: f32 = bounds.width.into();
        let base = if measured > 1. {
            measured
        } else if self.popup {
            740.
        } else {
            320. + f32::from(self.width) * 32.
        };
        let width = (base - 4.).max(1.) * 1.25_f32.powi(i32::from(self.zoom));
        (width, (width * 1.414 + 10.).max(viewport + 1.), viewport)
    }
    fn sync_page(&mut self) -> bool {
        let Some(Content::Pdf { pages, .. }) = &self.content else {
            return false;
        };
        let mut pos = self.scroll.offset();
        let (_, slot, viewport) = self.dimensions();
        if std::mem::take(&mut self.anchor) {
            pos.y = px(-(self.page as f32) * slot);
            self.scroll.set_offset(pos);
        }
        let next = crate::preview::visible_page(pos.y.into(), viewport, slot, *pages);
        if next == self.page {
            return false;
        }
        self.page = next;
        true
    }
    pub fn key(&mut self, stroke: &Keystroke) -> bool {
        if !self.focused {
            return false;
        }
        let mut pos = self.scroll.offset();
        let pages = match &self.content {
            Some(Content::Pdf { pages, .. }) => *pages,
            _ => 0,
        };
        if pages > 0 {
            match stroke.key.as_str() {
                "enter" if !self.jump.is_empty() => {
                    if let Some(page) = crate::preview::jump(&self.jump, pages) {
                        self.page = page;
                        self.anchor = true;
                        self.reload = true;
                    }
                    self.jump.clear();
                    return true;
                }
                "backspace" => {
                    self.jump.pop();
                    return true;
                }
                "escape" if !self.jump.is_empty() => {
                    self.jump.clear();
                    return true;
                }
                key if key.len() == 1
                    && key.as_bytes()[0].is_ascii_digit()
                    && (key != "0" || !self.jump.is_empty()) =>
                {
                    if self.jump.len() < 10 {
                        self.jump.push_str(key);
                    }
                    return true;
                }
                "+" | "=" | "-" | "0" | "[" | "]" => self.anchor = true,
                _ => self.jump.clear(),
            }
        }
        match stroke.key.as_str() {
            "escape" | "q" => {
                self.popup = false;
                self.focused = false;
                self.fixed = None;
                self.browse_cursor = None;
            }
            "j" if !self.popup => pos.y -= px(60.),
            "k" if !self.popup => pos.y += px(60.),
            "down" => pos.y -= px(60.),
            "up" => pos.y += px(60.),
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
                self.anchor = true;
                pos = Default::default();
            }
            "pageup" | "p" if pages > 0 && self.page > 0 => {
                self.page -= 1;
                self.reload = true;
                self.anchor = true;
                pos = Default::default();
            }
            _ => {}
        }
        self.scroll.set_offset(pos);
        true
    }

    fn nominal_dock_width(&self) -> f32 {
        352. + 32. * f32::from(self.width)
    }

    pub(super) fn dock_width_at(&self, window_width: f32) -> f32 {
        if self.side && !self.popup {
            self.nominal_dock_width().min(window_width * 0.6)
        } else {
            0.
        }
    }

    fn render(&self, window: &Window, cx: &mut Context<WorkspaceWindow>) -> AnyElement {
        let mut title = if self.focused {
            "Preview · Esc back"
        } else {
            "Preview · click or :FylerPreview focus"
        }
        .to_owned();
        let viewport = window.viewport_size();
        let caption = crate::titlebar_layout::HEIGHT;
        // 12 px scrim padding plus a one pixel border on each side.
        let available = (
            (viewport.width.as_f32() - 26.).max(1.),
            (viewport.height.as_f32() - caption - 26.).max(1.),
        );
        let bitmap_popup = match &self.content {
            Some(Content::Bitmap { width, height, .. }) if self.popup => Some(
                crate::preview::bitmap_popup_image_size(*width, *height, available, self.zoom),
            ),
            _ => None,
        };
        let mut body = div()
            .id("preview-content")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .track_scroll(&self.scroll);
        match &self.content {
            Some(Content::Pdf { pages, strip }) => {
                title.push_str(&format!(" · PDF {}/{}", self.page + 1, pages));
                if !self.jump.is_empty() {
                    title.push_str(&format!(" · Go to {} ↵", self.jump));
                }
                let (width, slot, _) = self.dimensions();
                body = body
                    .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                    .child(
                        div()
                            .relative()
                            .flex_none()
                            .w(px(width))
                            .h(px(slot * *pages as f32))
                            .children(strip.iter().map(|page| {
                                let h = width * page.height as f32 / page.width as f32;
                                let scale = ((slot - 8.) / h).min(1.);
                                img(page.image.clone())
                                    .absolute()
                                    .left(px(width * (1. - scale) / 2.))
                                    .top(px(slot * page.index as f32))
                                    .w(px(width * scale))
                                    .h(px(h * scale))
                            })),
                    );
            }
            Some(Content::Bitmap {
                image,
                width,
                height,
            }) => {
                let (w, h) = bitmap_popup.unwrap_or_else(|| {
                    let factor = 1.25_f32.powi(i32::from(self.zoom));
                    let w = (320. + f32::from(self.width) * 32.) * factor;
                    (w, w * *height as f32 / *width as f32)
                });
                body = body.child(img(image.clone()).flex_none().w(px(w)).h(px(h)));
            }
            Some(Content::Text { label, lines }) => {
                title.push_str(&format!(" · {label}"));
                body = body
                    .font_family("Consolas")
                    .text_size(px(14. + f32::from(self.zoom)))
                    .children(lines.iter().enumerate().map(|(i, line)| line.draw(i)));
            }
            Some(Content::Unavailable) => {
                body = body.child("Unavailable · access, format, safety or timeout")
            }
            None if self.lease.target.is_none() => {
                body = body.child("Select a file in a clean, online pane.")
            }
            None => body = body.child("Reading…"),
        }
        let panel = if self.popup {
            components::popup_panel()
        } else {
            components::surface()
                .border_l_1()
                .border_color(rgb(components::OUTLINE))
        }
        .id("preview-panel")
        .occlude()
        .flex()
        .flex_col()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .when(self.focused, |panel| {
            panel.border_color(rgb(Tone::Accent.color()))
        })
        .on_click(cx.listener(|this, _, _, cx| {
            this.preview.focused = true;
            cx.notify();
            cx.stop_propagation();
        }))
        .when(bitmap_popup.is_none(), |panel| {
            panel.child(components::dialog_header(title))
        })
        .child(body.when(bitmap_popup.is_none(), |body| body.mx_3()))
        .when(bitmap_popup.is_none(), |panel| {
            panel.child(
                components::dialog_footer().child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(Tone::Muted.color()))
                        .child(if self.popup {
                        "j/k next/previous file · arrows pan · +/- zoom · r rotate · PDF n/p or # Enter"
                    } else {
                        "hjkl pan · +/- zoom · r rotate · PDF n/p or # Enter"
                    }),
                ),
            )
        });
        if self.popup {
            let panel = if let Some((w, h)) = bitmap_popup {
                panel
                    .flex_none()
                    .w(px(w.min(available.0) + 2.))
                    .h(px(h.min(available.1) + 2.))
            } else {
                panel.w(relative(0.8)).h(relative(0.85))
            };
            components::modal_scrim(true)
                .top(px(caption))
                .py_3()
                .child(panel)
                .into_any_element()
        } else {
            panel
                .w(px(self.nominal_dock_width()))
                .max_w(relative(0.6))
                .h_full()
                .flex_none()
                .into_any_element()
        }
    }
}
impl WorkspaceWindow {
    pub(super) fn preview_browse_key(&mut self, stroke: &Keystroke) -> bool {
        if !self.preview.popup
            || !self.preview.focused
            || self.dialogs.is_open()
            || self.dialogs.review_pending()
            || self.operation_in_flight()
            || self.workspace.ime.composing()
            || self
                .global
                .as_ref()
                .and_then(super::global::Global::session)
                .is_some()
            || stroke.modifiers.number_of_modifiers() != 0
        {
            return false;
        }
        let direction = match stroke.key.as_str() {
            "j" => BrowseDirection::Next,
            "k" => BrowseDirection::Previous,
            _ => return false,
        };
        if let Some(row) = self.workspace.browse_preview(
            self.preview.browse_cursor.as_ref(),
            self.preview.fixed.as_ref(),
            direction,
        ) {
            // After the first step even a context-menu preview follows the
            // real listing cursor. The normal lease discards older reads.
            self.preview.fixed = None;
            self.preview.browse_cursor = Some(row);
        }
        true
    }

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
        // A timer only schedules repaint. Never render an expired frame
        // while the main event queue is catching up.
        if view
            .displayed
            .is_some_and(|proof| !proof.valid(Instant::now()))
        {
            view.anchor = true;
            view.clear(window);
        }
        if view.lease.target != current {
            view.zoom = 0;
            view.rotation = 0;
            view.page = 0;
            view.anchor = false;
            view.jump.clear();
            view.scroll.set_offset(Default::default());
        }
        let same_target = view.lease.target == current && current.is_some();
        let moved = same_target && view.sync_page();
        let reload = std::mem::take(&mut view.reload);
        if view.lease.change(current, reload || moved) {
            // Neighbour pages stay visible while the next bounded strip
            // arrives, but never beyond the originating three-second lease.
            if !same_target || !matches!(view.content, Some(Content::Pdf { .. })) {
                view.clear(window);
            }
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
        visible.then(|| view.render(window, cx))
    }

    pub(super) fn preview_source(
        &mut self,
        request: u64,
        source: Option<Box<PreviewAddress>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = &mut self.preview;
        if !view.lease.current(request) {
            return;
        }
        let Some(source) = source else {
            view.clear(window);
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
                let (proof, doc) = cx
                    .background_executor()
                    .spawn(async move {
                        let proof = Freshness::new(request, Instant::now());
                        (
                            proof,
                            crate::shell_host::preview(*source, page, rotation, &cancel).ok(),
                        )
                    })
                    .await;
                let received = cx.update(|window, cx| {
                    weak.update(cx, |this, cx| {
                        if !this.preview.lease.current(request) {
                            return None;
                        }
                        let doc =
                            doc.filter(|doc| proof.valid(Instant::now()) && doc.validate().is_ok());
                        // Renew in place when the reauthorized pixel buffer is identical.
                        // Avoid evicting and uploading the same GPU texture each refresh.
                        let keep_bitmap = doc.as_ref().is_some_and(|doc| {
                            this.preview
                                .content
                                .as_ref()
                                .is_some_and(|visible| visible.matches_bitmap(doc))
                        }) && proof.valid(Instant::now());
                        if keep_bitmap {
                            this.preview.displayed = Some(proof);
                            return Some(true);
                        }
                        let result = doc
                            .and_then(Content::from_doc)
                            .filter(|_| proof.valid(Instant::now()));
                        let ok = result.is_some();
                        let bitmap = matches!(result, Some(Content::Bitmap { .. }));
                        this.preview.clear(window);
                        this.preview.displayed = ok.then_some(proof);
                        this.preview.content = Some(result.unwrap_or(Content::Unavailable));
                        cx.notify();
                        ok.then_some(bitmap)
                    })
                });
                if let Ok(Ok(Some(bitmap))) = received {
                    // Refresh before expiry. Clear if the fresh worker is delayed,
                    // even if a watcher missed a permission/content change.
                    cx.background_executor()
                        .timer(if bitmap {
                            proof.refresh_bitmap_after(Instant::now())
                        } else {
                            proof.refresh_after(Instant::now())
                        })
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
                        .timer(proof.expires_after(Instant::now()))
                        .await;
                    let _ = cx.update(|window, cx| {
                        weak.update(cx, |this, cx| {
                            if this.preview.displayed.is_some_and(|p| p.serial == request) {
                                this.preview.anchor = true;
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

#[cfg(test)]
#[test]
fn bitmap_refresh_reuses_only_identical_dimensions_and_pixels() {
    let doc = |data| Document {
        header: Header::Bitmap {
            width: 1,
            height: 1,
        },
        data,
    };
    let content = Content::from_doc(doc(vec![10, 20, 30, 255])).unwrap();
    assert!(content.matches_bitmap(&doc(vec![10, 20, 30, 255])));
    assert!(!content.matches_bitmap(&doc(vec![11, 20, 30, 255])));
    assert!(!content.matches_bitmap(&Document {
        header: Header::Bitmap {
            width: 1,
            height: 2
        },
        data: vec![10, 20, 30, 255, 10, 20, 30, 255],
    }));
}
