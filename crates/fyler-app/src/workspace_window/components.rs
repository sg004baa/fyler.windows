//! Shared purple GPUI presentation. Callers own labels, actions and state.
use gpui::{
    Div, ElementId, FontWeight, SharedString, Stateful, div, prelude::*, px, relative, rgb, rgba,
};

pub(super) mod workspace;

use crate::design_tokens::{color, geometry, radius, space, typography};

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
            Self::Text => color::TEXT,
            Self::Muted => color::MUTED,
            Self::Info => color::INFO,
            Self::Success => color::SUCCESS,
            Self::Warning => color::WARNING,
            Self::Error => color::ERROR,
            Self::Accent => color::FOCUS,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ButtonKind {
    Primary,
    Secondary,
}

pub(super) fn surface() -> Div {
    div()
        .font_family(typography::UI_FAMILY)
        .text_size(px(typography::BODY))
        .bg(rgb(color::PANEL))
        .text_color(rgb(Tone::Text.color()))
}

pub(super) fn popup_panel() -> Div {
    surface()
        .rounded(px(radius::CONTROL))
        .border_1()
        .border_color(rgb(color::PANEL_OUTLINE))
}

pub(super) fn modal_panel(id: &'static str, width: f32) -> Stateful<Div> {
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_col()
        .w(px(width))
        .max_w_full()
        .max_h(relative(geometry::MODAL_MAX_HEIGHT_FRACTION))
        .rounded(px(radius::DIALOG))
        .overflow_hidden()
        .font_family(typography::UI_FAMILY)
        .text_size(px(typography::BODY))
        .bg(rgb(color::PANEL))
        .text_color(rgb(Tone::Text.color()))
        .border_1()
        .border_color(rgb(color::PANEL_OUTLINE))
}

pub(super) fn dialog_header(title: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap_2()
        .px_4()
        .pt_4()
        .pb_2()
        .child(
            div()
                .min_w_0()
                .text_size(px(typography::DIALOG_HEADING))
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
        .px_4()
        .pt_2()
        .pb_4()
}

pub(super) fn dialog_footer() -> Div {
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap_2()
        .px_4()
        .pt_2()
        .pb_4()
}

/// Only styles a button. The caller must not attach click handlers while disabled.
pub(super) fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    disabled: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id)
        .rounded(px(radius::CONTROL))
        .flex_none()
        .font_family(typography::UI_FAMILY);
    let base = match kind {
        ButtonKind::Primary => base
            .px_3()
            .py_2()
            .text_size(px(typography::BODY))
            .border_1()
            .border_color(rgb(color::PRIMARY_BORDER))
            .bg(rgb(color::PRIMARY)),
        ButtonKind::Secondary => base
            .px_3()
            .py_2()
            .text_size(px(typography::BODY))
            .border_1()
            .border_color(rgb(color::CONTROL_BORDER)),
    };
    let base = base.child(label.into());
    if disabled {
        base.opacity(0.55)
    } else {
        let hover = match kind {
            ButtonKind::Primary => color::PRIMARY_HOVER,
            ButtonKind::Secondary => color::HOVER,
        };
        base.cursor_pointer()
            .hover(move |style| style.bg(rgb(hover)))
    }
}

/// Selection is a single quiet rounded surface, independent of the action
/// target or row hitbox. The rail keeps keyboard focus unmistakable.
pub(super) fn selection_surface(fill: u32, accent: u32, horizontal_inset: f32) -> Div {
    div()
        .absolute()
        .left(px(horizontal_inset))
        .right(px(horizontal_inset))
        .top(px(space::XS))
        .bottom(px(space::XS))
        .rounded(px(radius::ROW))
        .bg(rgb(fill))
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(space::SM))
                .bottom(px(space::SM))
                .w(px(geometry::RAIL_WIDTH))
                .rounded(px(radius::RAIL))
                .bg(rgb(accent)),
        )
}

pub(super) fn selectable_row(selected: bool) -> Div {
    div()
        .relative()
        .flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .w_full()
        .min_h(px(geometry::ROW_HEIGHT))
        .px_2()
        .py_1()
        .rounded(px(radius::ROW))
        .when(selected, |row| {
            row.child(selection_surface(color::SELECTION, color::FOCUS, 0.))
        })
}

/// The prompt shares a measured caret container with IME entry; the caller
/// retains the actual composition/caret and action routing.
pub(super) fn search_query_line() -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .min_w_0()
        .font_family(typography::MONO_FALLBACK)
        .text_size(px(typography::BODY))
}

/// Primary filename and secondary original location remain on the same row.
/// No hidden path is used for action dispatch: callers retain the exact hit.
pub(super) fn path_result(name: String, location: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .min_w_0()
        .flex_1()
        .overflow_hidden()
        .child(div().min_w_0().flex_1().truncate().child(name))
        .when(!location.is_empty(), |row| {
            row.child(
                div()
                    .w(relative(1. - geometry::RESULT_NAME_FRACTION))
                    .min_w_0()
                    .flex_none()
                    .truncate()
                    .text_size(px(typography::COMPACT_BODY))
                    .text_color(rgb(color::MUTED))
                    .child(location),
            )
        })
}

/// Mark has its own aligned slot and does not alter the filename origin.
pub(super) fn result_mark(marked: bool) -> Div {
    div()
        .flex_none()
        .w(px(geometry::RESULT_MARK_WIDTH))
        .text_center()
        .text_color(rgb(color::MARK))
        .when(marked, |mark| mark.child("✓"))
}

pub(super) fn modal_scrim(clear: bool) -> Div {
    div()
        .absolute()
        .inset_0()
        .top(px(geometry::TITLEBAR_HEIGHT))
        // Hit testing is independent of the visual alpha.
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .p_3()
        .when(!clear, |scrim| scrim.bg(rgba(color::SCRIM)))
}

pub(super) fn status_text(tone: Tone, text: impl Into<SharedString>) -> Div {
    div()
        .py_1()
        .text_color(rgb(tone.color()))
        .child(text.into())
}

/// Adopt the same hover state after assigning a surface-specific element ID.
pub(super) fn row_hover(style: gpui::StyleRefinement) -> gpui::StyleRefinement {
    style.bg(rgb(color::HOVER))
}
