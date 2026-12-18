//! Presentational components for the workspace. Navigation, input routing and
//! row attestation stay with the callers; these constructors paint supplied state.
use std::sync::Arc;

use gpui::{Div, FontWeight, RenderImage, Stateful, div, prelude::*, px, relative, rgb};

use crate::workspace_palette::{DetailColumns, Palette, RowSignal, listing_kind};

pub(in crate::workspace_window) fn workspace_shell(chrome: Palette) -> Div {
    div()
        .size_full()
        .relative()
        .bg(rgb(chrome.canvas))
        .text_color(rgb(chrome.chrome_text(true)))
}

pub(in crate::workspace_window) fn workspace_content(content_width: f32) -> Div {
    div()
        .flex()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .px(px(if content_width >= 780. { 28. } else { 8. }))
        .py_2()
        .gap_2()
}

pub(in crate::workspace_window) fn tab_strip() -> Stateful<Div> {
    div()
        .id("workspace-tabs")
        .flex()
        .items_center()
        .gap_1()
        .py_1()
        .min_w_0()
        .max_w(relative(1.0))
        .overflow_x_scroll()
}

pub(in crate::workspace_window) fn tab_item(chrome: Palette, selected: bool) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .w(px(148.))
        .h(px(42.))
        .pl_4()
        .pr_2()
        .gap_2()
        .rounded_full()
        .border_1()
        .border_color(rgb(if selected {
            chrome.active_tab_border
        } else {
            chrome.tab
        }))
        .bg(rgb(if selected {
            chrome.active_tab
        } else {
            chrome.tab
        }))
        .text_color(rgb(if selected {
            chrome.active_tab_text()
        } else {
            chrome.tab_text()
        }))
}

pub(in crate::workspace_window) fn tab_select_target(
    pane: u64,
    folder: Option<Arc<RenderImage>>,
    title: String,
) -> Stateful<Div> {
    div()
        .id(("workspace-tab", pane))
        .min_w_0()
        .flex_1()
        .truncate()
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_none()
                .size(px(19.))
                .children(folder.map(|image| gpui::img(image).size_full())),
        )
        .child(div().min_w_0().truncate().child(title))
}

pub(in crate::workspace_window) fn tab_close(chrome: Palette, pane: u64) -> Stateful<Div> {
    tab_glyph(chrome, ("workspace-tab-close", pane), "×", 24., 19.)
}

pub(in crate::workspace_window) fn tab_toolbar(chrome: Palette) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .min_w_0()
        .gap_2()
        .px_3()
        .py_1()
        .bg(rgb(chrome.canvas))
        .text_size(px(14.))
}

pub(in crate::workspace_window) fn tab_add(chrome: Palette) -> Stateful<Div> {
    tab_glyph(chrome, "workspace-tab-new", "+", 33., 23.)
}

fn tab_glyph(
    chrome: Palette,
    id: impl Into<gpui::ElementId>,
    glyph: &'static str,
    button_size: f32,
    font_size: f32,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(button_size))
        .rounded_full()
        .hover(|button| button.bg(rgb(chrome.tab)))
        .cursor_pointer()
        .text_size(px(font_size))
        .child(glyph)
}

pub(in crate::workspace_window) fn pane_header(palette: Palette, focused: bool) -> Div {
    div()
        .relative()
        .px_2()
        .py_1()
        .bg(rgb(palette.header))
        .text_color(rgb(palette.chrome_text(focused)))
        .when(focused, |header| {
            header.child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(8.))
                    .w(px(28.))
                    .h(px(2.))
                    .bg(rgb(palette.focus)),
            )
        })
}

pub(in crate::workspace_window) fn pane_status(
    palette: Palette,
    focused: bool,
    family: gpui::SharedString,
    left: String,
    right: String,
) -> Div {
    div()
        .relative()
        .px_2()
        .py_1()
        .font_family(family)
        .text_size(px(15.))
        .bg(rgb(palette.header))
        .text_color(rgb(palette.chrome_text(focused)))
        .flex()
        .justify_between()
        .child(div().min_w_0().truncate().child(left))
        .child(div().pl_2().flex_none().child(right))
}

pub(in crate::workspace_window) fn listing_row(
    palette: Palette,
    signal: RowSignal,
    row_height: f32,
) -> Div {
    div()
        .relative()
        .h(px(row_height))
        .flex_none()
        .flex()
        .items_center()
        .overflow_hidden()
        .rounded(px(9.))
        .bg(rgb(palette.row(signal)))
}

pub(in crate::workspace_window) fn listing_number(
    palette: Palette,
    signal: RowSignal,
    number_width: f32,
    number: Option<String>,
) -> Div {
    div()
        .flex_none()
        .w(px(number_width))
        .px_1()
        .text_center()
        .font_family("Segoe UI")
        .text_size(px(14.))
        .text_color(rgb(if signal.has_cursor() {
            palette.text
        } else {
            palette.muted
        }))
        .truncate()
        .children(number)
}

pub(in crate::workspace_window) fn listing_cursor_outline(palette: Palette) -> Div {
    div()
        .absolute()
        .inset_0()
        .rounded(px(9.))
        .border_1()
        .border_color(rgb(palette.cursor_border))
}

pub(in crate::workspace_window) fn breadcrumb_toolbar(chrome: Palette) -> Div {
    div()
        .flex()
        .flex_none()
        .min_w_0()
        .items_center()
        .gap_3()
        .px_3()
        .py_2()
        .bg(rgb(chrome.canvas))
        .text_size(px(15.))
}

pub(in crate::workspace_window) fn trail_toggle(chrome: Palette, enabled: bool) -> Stateful<Div> {
    div()
        .id("studio-trail-toggle")
        .max_w(relative(0.34))
        .flex_none()
        .px_2()
        .py_1()
        .rounded_full()
        .border_1()
        .border_color(rgb(chrome.border))
        .bg(rgb(if enabled { chrome.tab } else { chrome.header }))
        .text_color(rgb(if enabled {
            chrome.tab_text()
        } else {
            chrome.chrome_text(true)
        }))
        .cursor_pointer()
        .text_size(px(12.))
        .truncate()
}

pub(in crate::workspace_window) fn breadcrumb_path() -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .flex_1()
        .gap_2()
        .overflow_hidden()
}

pub(in crate::workspace_window) fn breadcrumb_separator(chrome: Palette) -> Div {
    div()
        .flex_none()
        .text_color(rgb(chrome.chrome_text(false)))
        .child("›")
}

pub(in crate::workspace_window) fn breadcrumb_ancestor(
    chrome: Palette,
    index: usize,
    label: String,
) -> Stateful<Div> {
    div()
        .id(("listing-breadcrumb", index))
        .min_w_0()
        .max_w(relative(0.22))
        .truncate()
        .text_color(rgb(chrome.chrome_text(false)))
        .child(label)
}

/// An ancestor and separator share one shrinkable slot. The current
/// folder therefore cannot disappear behind separators in a narrow split.
pub(in crate::workspace_window) fn compact_breadcrumb_segment(
    segment: impl IntoElement,
    chrome: Palette,
) -> Div {
    div()
        .flex()
        .min_w_0()
        .max_w(relative(0.22))
        .gap_1()
        .overflow_hidden()
        .child(segment)
        .child(breadcrumb_separator(chrome))
}

pub(in crate::workspace_window) fn breadcrumb_current(chrome: Palette, label: String) -> Div {
    div()
        .min_w_0()
        .flex_1()
        .truncate()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(chrome.chrome_text(true)))
        .child(label)
}

pub(in crate::workspace_window) fn terminal_strip(
    chrome: Palette,
    family: gpui::SharedString,
) -> Stateful<Div> {
    div()
        .id("studio-terminal")
        .flex()
        .flex_none()
        .min_w_0()
        .px_4()
        .py_2()
        .gap_3()
        .items_center()
        .overflow_hidden()
        .bg(rgb(chrome.canvas))
        .text_color(rgb(chrome.chrome_text(true)))
        .font_family(family)
        .text_size(px(13.))
}

pub(in crate::workspace_window) fn terminal_mode(
    chrome: Palette,
    focused: bool,
    mode_bg: u32,
    mode_fg: u32,
    mode: String,
) -> Div {
    div()
        .max_w(relative(0.36))
        .flex_none()
        .truncate()
        .px_4()
        .py_2()
        .rounded_full()
        .border_1()
        .border_color(rgb(if focused {
            chrome.active_tab_border
        } else {
            chrome.border
        }))
        .bg(rgb(mode_bg))
        .text_color(rgb(mode_fg))
        .child(mode)
}

/// Paint only cached, attested details in the space excluded from grid resizing.
pub(in crate::workspace_window) fn listing_details(
    columns: DetailColumns,
    info: &fyler_core::fileinfo::FileInfo,
    name: &str,
    directory: bool,
    palette: Palette,
    signal: RowSignal,
) -> gpui::Div {
    let cell = |width, text: String| div().w(px(width)).flex_none().px_1().truncate().child(text);
    div()
        .absolute()
        .top_0()
        .h_full()
        .w(px(columns.width()))
        .flex()
        .items_center()
        .font_family("Segoe UI")
        .text_size(px(13.))
        .bg(rgb(palette.row(signal)))
        .text_color(rgb(if signal.has_cursor() {
            palette.text
        } else {
            palette.muted
        }))
        .child(cell(
            DetailColumns::DATE,
            info.modified.clone().unwrap_or_default(),
        ))
        .when(columns == DetailColumns::All, |meta| {
            meta.child(cell(DetailColumns::KIND, listing_kind(name, directory)))
        })
        .child(
            cell(
                DetailColumns::SIZE,
                info.size
                    .map(fyler_core::fileinfo::human_readable_size)
                    .unwrap_or_default(),
            )
            .text_right(),
        )
}

pub(in crate::workspace_window) struct ListingIcon {
    pub image: Option<Arc<RenderImage>>,
    pub folder: bool,
    pub cloud: bool,
}

pub(in crate::workspace_window) fn listing_icon(
    palette: Palette,
    signal: RowSignal,
    width: f32,
    height: f32,
    decoration: Option<ListingIcon>,
) -> Div {
    div()
        .w(px(width))
        .h(px(height))
        .relative()
        .flex_none()
        .flex()
        .justify_center()
        .items_center()
        .when_some(
            decoration,
            |slot,
             ListingIcon {
                 image,
                 folder,
                 cloud,
             }| {
                let slot = if let Some(image) = image {
                    slot.child(gpui::img(image).size(px(22.)))
                } else {
                    slot.child(
                        div()
                            .w(px(if folder { 14. } else { 10. }))
                            .h(px(if folder { 10. } else { 13. }))
                            .border_1()
                            .border_color(rgb(if folder { 0xd8bc7a } else { 0x8da5b8 }))
                            .rounded_sm(),
                    )
                };
                slot.when(cloud, |slot| {
                    slot.child(
                        div()
                            .absolute()
                            .right_0()
                            .bottom_0()
                            .size(px(6.))
                            .rounded_full()
                            .bg(rgb(0x6dc9ff)),
                    )
                })
            },
        )
        .when(signal.has_mark(), |slot| {
            slot.child(
                div()
                    .absolute()
                    .top(px(2.))
                    .right(px(1.))
                    .size(px(4.))
                    .bg(rgb(palette.mark)),
            )
        })
}

pub(in crate::workspace_window) type GridTextRun = (u32, u32, String, usize);

pub(in crate::workspace_window) fn grid_text_runs(
    runs: Vec<GridTextRun>,
    width: f32,
    surface: u32,
) -> impl Iterator<Item = Div> {
    runs.into_iter().map(move |(fg, bg, text, cells)| {
        div()
            .flex_none()
            .w(px(cells as f32 * width))
            .whitespace_nowrap()
            .when(bg != surface, |run| run.bg(rgb(bg)))
            .text_color(rgb(fg))
            .child(text)
    })
}

pub(in crate::workspace_window) fn pane_shell(
    id: u64,
    focus: &gpui::FocusHandle,
    palette: Palette,
    split: bool,
) -> Stateful<Div> {
    div()
        .id(("workspace-pane", id))
        .track_focus(focus)
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .when(split, |p| p.border_1().border_color(rgb(palette.border)))
}

pub(in crate::workspace_window) fn pane_listing(
    palette: Palette,
    family: gpui::SharedString,
) -> Div {
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .bg(rgb(palette.workspace))
        .font_family(family)
        .text_size(px(15.))
}

pub(in crate::workspace_window) fn trail_sidebar(chrome: Palette) -> Div {
    div()
        .w(px(176.))
        .max_w(relative(0.22))
        .h_full()
        .min_h_0()
        .flex_none()
        .flex()
        .flex_col()
        .overflow_hidden()
        .border_r_1()
        .border_color(rgb(chrome.border))
        .bg(rgb(chrome.header))
        .text_size(px(13.))
}

pub(in crate::workspace_window) fn trail_link(
    chrome: Palette,
    key: (&'static str, usize),
    label: String,
    indent: usize,
    actionable: bool,
) -> Stateful<Div> {
    div()
        .id(key)
        .pl(px(8. + 8. * indent as f32))
        .pr_2()
        .py_1()
        .truncate()
        .text_color(rgb(chrome.chrome_text(actionable)))
        .child(label)
}
