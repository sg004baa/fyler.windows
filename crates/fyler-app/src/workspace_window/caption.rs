//! The titlebar owns GPUI hit boxes, not mouse click handlers for system
//! operations. On Windows the backend turns these areas into non-client
//! caption hit codes and handles the native frame/sizing/message sequence.
use crate::design_tokens::{color, typography};
use gpui::{Div, WindowControlArea, div, prelude::*, px, rgb};

use crate::{titlebar_layout, workspace_palette::Palette};

pub(super) fn drag_gap() -> Div {
    div()
        .h_full()
        .flex_1()
        .min_w(px(titlebar_layout::DRAG_WIDTH))
        .window_control_area(WindowControlArea::Drag)
}

pub(super) fn buttons(chrome: Palette, maximized: bool) -> Div {
    let button = |id, area, glyph| {
        let hover = if matches!(area, WindowControlArea::Close) {
            color::CAPTION_CLOSE_HOVER
        } else {
            chrome.tab
        };
        div()
            .id(id)
            .occlude()
            .flex_none()
            .h_full()
            .w(px(titlebar_layout::CONTROL_WIDTH))
            .flex()
            .justify_center()
            .items_center()
            .window_control_area(area)
            .hover(move |button| {
                let button = button.bg(rgb(hover));
                if matches!(area, WindowControlArea::Close) {
                    button.text_color(rgb(color::CAPTION_CLOSE_TEXT))
                } else {
                    button
                }
            })
            .child(glyph)
    };
    div()
        .flex()
        .flex_none()
        .h_full()
        // Native system glyphs: the Windows built-in icon font works on
        // both Windows 10 and 11; hit tests remain independent of glyphs.
        .font_family(typography::CAPTION_GLYPH_FAMILY)
        .text_size(px(typography::CAPTION_GLYPH))
        .text_color(rgb(chrome.canvas_text(false)))
        .child(button(
            "window-minimize",
            WindowControlArea::Min,
            "\u{e921}",
        ))
        .child(button(
            "window-maximize",
            WindowControlArea::Max,
            if maximized { "\u{e923}" } else { "\u{e922}" },
        ))
        .child(button("window-close", WindowControlArea::Close, "\u{e8bb}"))
}
