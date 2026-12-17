//! Shared purple GPUI presentation. Callers own labels, actions and state.
use gpui::{
    Div, ElementId, FontWeight, SharedString, Stateful, div, prelude::*, px, relative, rgb, rgba,
};

pub(super) mod workspace;

use crate::workspace_palette::{NATIVE_SELECTION, NATIVE_SELECTION_OUTLINE, NATIVE_TEXT};

const PANEL: u32 = 0x19171d;
pub(super) const OUTLINE: u32 = 0x65606c;
const DIVIDER: u32 = 0x312c37;
const CONTROL: u32 = 0x292530;
const CONTROL_BORDER: u32 = 0x585260;
const ACTIVE: u32 = 0x6633a0;
const ACTIVE_HOVER: u32 = 0x783bb9;
const ACTIVE_BORDER: u32 = 0xa15bdf;
const SELECTION_HOVER: u32 = 0x332243;
const SCRIM: u32 = 0x1914_2064;

#[derive(Clone, Copy)]
pub(super) enum Tone {
    Text,
    Muted,
    Info,
    Success,
    Warning,
    Error,
    Accent,
}

impl Tone {
    pub(super) const fn color(self) -> u32 {
        match self {
            Self::Text => NATIVE_TEXT,
            Self::Muted => 0xaaa4b1,
            Self::Info => 0x9bbce8,
            Self::Success => 0x9bd4b0,
            Self::Warning => 0xffce62,
            Self::Error => 0xf0a2a5,
            Self::Accent => 0xc6a2f0,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ButtonKind {
    Primary,
    Secondary,
    Icon,
}

pub(super) fn surface() -> Div {
    div().bg(rgb(PANEL)).text_color(rgb(Tone::Text.color()))
}

pub(super) fn popup_panel() -> Div {
    surface()
        .rounded(px(8.))
        .shadow_xl()
        .border_1()
        .border_color(rgb(OUTLINE))
}

pub(super) fn modal_panel(id: &'static str, width: f32) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_col()
        .w(px(width))
        .max_w_full()
        .max_h(relative(0.95))
        .rounded(px(16.))
        .shadow_xl()
        .bg(rgb(PANEL))
        .text_color(rgb(Tone::Text.color()))
        .border_1()
        .border_color(rgb(OUTLINE))
}

pub(super) fn dialog_header(title: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap_2()
        .px_5()
        .pt_4()
        .pb_2()
        .child(
            div()
                .min_w_0()
                .text_size(px(19.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
}

pub(super) fn dialog_body() -> Stateful<Div> {
    dialog_body_for("dialog-body")
}

/// Each stage may have independent scroll state without changing its layout.
pub(super) fn dialog_body_for(id: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .flex_shrink_1()
        .min_h_0()
        .overflow_y_scroll()
        .px_5()
        .pb_5()
}

pub(super) fn dialog_footer() -> Div {
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap_2()
        .px_5()
        .py_4()
        .border_t_1()
        .border_color(rgb(DIVIDER))
}

pub(super) fn divider() -> Div {
    div().border_t_1().border_color(rgb(DIVIDER))
}

/// Only styles a button. The caller must not attach click handlers while disabled.
pub(super) fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    disabled: bool,
) -> Stateful<Div> {
    let base = div().id(id).rounded(px(8.)).flex_none();
    let base = match kind {
        ButtonKind::Primary => base
            .px_3()
            .py_2()
            .text_size(px(14.))
            .border_1()
            .border_color(rgb(ACTIVE_BORDER))
            .bg(rgb(ACTIVE)),
        ButtonKind::Secondary => base
            .px_3()
            .py_2()
            .text_size(px(14.))
            .border_1()
            .border_color(rgb(CONTROL_BORDER)),
        ButtonKind::Icon => base
            .px_2()
            .text_size(px(23.))
            .text_color(rgb(Tone::Muted.color())),
    };
    let base = base.child(label.into());
    if disabled {
        base.opacity(0.55)
    } else {
        let hover = match kind {
            ButtonKind::Primary => ACTIVE_HOVER,
            ButtonKind::Secondary | ButtonKind::Icon => SELECTION_HOVER,
        };
        base.cursor_pointer()
            .hover(move |style| style.bg(rgb(hover)))
    }
}

pub(super) fn pill(tone: Tone) -> Div {
    div()
        .flex_none()
        .rounded_full()
        .px_2()
        .py_1()
        .bg(rgb(CONTROL))
        .text_color(rgb(tone.color()))
        .text_size(px(12.))
}

pub(super) fn selectable_row(selected: bool) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .px_2()
        .py_1()
        .rounded(px(8.))
        .border_1()
        .border_color(rgba(0x0000_0000))
        .when(selected, |row| {
            row.bg(rgb(NATIVE_SELECTION))
                .border_color(rgb(NATIVE_SELECTION_OUTLINE))
        })
}

pub(super) fn modal_scrim(clear: bool) -> Div {
    div()
        .absolute()
        .inset_0()
        // Hit testing is independent of the visual alpha.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .px_3()
        .when(!clear, |scrim| scrim.bg(rgba(SCRIM)))
}

pub(super) fn status_text(tone: Tone, text: impl Into<SharedString>) -> Div {
    div()
        .py_1()
        .text_color(rgb(tone.color()))
        .child(text.into())
}

/// Adopt the same hover state after assigning a surface-specific element ID.
pub(super) fn row_hover(style: gpui::StyleRefinement) -> gpui::StyleRefinement {
    style.bg(rgb(SELECTION_HOVER))
}
