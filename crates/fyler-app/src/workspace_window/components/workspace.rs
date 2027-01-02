//! Presentational components for the workspace. Navigation, input routing and
//! row attestation stay with the callers; these constructors paint supplied state.
use crate::design_tokens::{color, geometry, radius, space, typography};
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

pub(in crate::workspace_window) fn workspace_content() -> Div {
    div().flex().flex_1().min_h_0().min_w_0()
}

pub(in crate::workspace_window) fn tab_strip(budget: f32) -> Stateful<Div> {
    div()
        .id("workspace-tabs")
        .flex()
        .items_center()
        .gap_1()
        .pl(px(geometry::TAB_LEFT_INSET))
        .h_full()
        .min_w_0()
        .max_w(px(budget))
        .overflow_x_scroll()
}

pub(in crate::workspace_window) fn tab_item(chrome: Palette, selected: bool) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .max_w(px(geometry::TAB_MAX_WIDTH))
        .h_full()
        .relative()
        .pl_2()
        .pr_2()
        .gap_2()
        .font_family(typography::UI_FAMILY)
        .text_color(rgb(chrome.tab_label(selected)))
        .when(selected, |tab| {
            tab.child(
                div()
                    .absolute()
                    .left_2()
                    .right_2()
                    .bottom(px(space::XS))
                    .h(px(geometry::RAIL_WIDTH))
                    .bg(rgb(chrome.focus)),
            )
        })
}

pub(in crate::workspace_window) fn tab_separator(chrome: Palette) -> Div {
    div()
        .flex_none()
        .text_color(rgb(chrome.canvas_text(false)))
        .child("/")
}

pub(in crate::workspace_window) fn tab_select_target(pane: u64, title: String) -> Stateful<Div> {
    div()
        .id(("workspace-tab", pane))
        .min_w_0()
        .truncate()
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_2()
        .child(div().min_w_0().truncate().child(title))
}

pub(in crate::workspace_window) fn tab_toolbar(chrome: Palette) -> Div {
    div()
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(px(crate::titlebar_layout::HEIGHT))
        .occlude()
        .flex()
        .flex_none()
        .items_center()
        .min_w_0()
        .bg(rgb(chrome.canvas))
        .border_b_1()
        .border_color(rgb(chrome.border))
        .text_size(px(typography::BODY))
}

pub(in crate::workspace_window) fn listing_row(
    palette: Palette,
    signal: RowSignal,
    row_height: f32,
) -> Div {
    // The last measured row can be shorter. Never squeeze the painted
    // selection below the complete text/caret box.
    let selection_inset = crate::listing_viewport::selection_inset(row_height);
    div()
        .relative()
        .h(px(row_height))
        .flex_none()
        .flex()
        .items_center()
        .overflow_hidden()
        .pr(px(geometry::LIST_EDGE_PADDING))
        // Inset only the painted selection, not the editor grid: hitboxes,
        // relative numbers, the text origin and the IME caret stay aligned.
        .bg(rgb(palette.workspace))
        .when(signal != RowSignal::Plain, |row| {
            row.child(
                div()
                    .absolute()
                    .left(px(geometry::LIST_EDGE_PADDING))
                    .right(px(geometry::LIST_EDGE_PADDING))
                    .top(px(selection_inset))
                    .bottom(px(selection_inset))
                    .rounded(px(radius::ROW))
                    .bg(rgb(palette.row(signal))),
            )
        })
        .when(signal.has_cursor(), |row| {
            row.child(
                div()
                    .absolute()
                    .left(px(geometry::LIST_EDGE_PADDING))
                    .top(px(geometry::RAIL_INSET_Y))
                    .bottom(px(geometry::RAIL_INSET_Y))
                    .w(px(geometry::RAIL_WIDTH))
                    .rounded(px(radius::RAIL))
                    .bg(rgb(palette.focus)),
            )
        })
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
        .px_2()
        .text_right()
        // Inherit the measured editor face so relative digits share a
        // stable right edge, even when the absolute number has more digits.
        .text_size(px(typography::METADATA))
        .text_color(rgb(palette.number_text(signal)))
        .when(signal.has_cursor(), |number| {
            number.font_weight(FontWeight::SEMIBOLD)
        })
        .truncate()
        .children(number)
}

pub(in crate::workspace_window) fn breadcrumb_toolbar(
    chrome: Palette,
    focused: bool,
    show_focus_stripe: bool,
) -> Div {
    div()
        .flex()
        .flex_none()
        .min_w_0()
        .items_center()
        .gap_3()
        .relative()
        .px_3()
        .h(px(geometry::BREADCRUMB_HEIGHT))
        .overflow_hidden()
        .bg(rgb(chrome.header))
        .text_color(rgb(chrome.breadcrumb_text(focused)))
        .font_family(typography::UI_FAMILY)
        .text_size(px(typography::COMPACT_BODY))
        .when(show_focus_stripe, |header| {
            header.child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(space::LG))
                    .w(px(geometry::PANE_FOCUS_WIDTH))
                    .h(px(geometry::RAIL_WIDTH))
                    .bg(rgb(chrome.focus)),
            )
        })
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
        .text_color(rgb(chrome.breadcrumb_text(false)))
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
        .max_w(relative(geometry::BREADCRUMB_SEGMENT_MAX_FRACTION))
        .truncate()
        .text_color(rgb(chrome.breadcrumb_text(false)))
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
        .max_w(relative(geometry::BREADCRUMB_SEGMENT_MAX_FRACTION))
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
        .text_color(rgb(chrome.breadcrumb_text(true)))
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
        .py(px(space::SM))
        .h(px(geometry::FOOTER_HEIGHT))
        .gap_3()
        .items_center()
        .overflow_hidden()
        .bg(rgb(chrome.canvas))
        .border_t_1()
        .border_color(rgb(chrome.border))
        .text_color(rgb(chrome.chrome_text(true)))
        .font_family(family)
        .text_size(px(typography::COMPACT_BODY))
}

pub(in crate::workspace_window) fn terminal_mode(mode_fg: u32, mode: String) -> Div {
    div()
        .max_w(relative(geometry::TERMINAL_MODE_MAX_FRACTION))
        .flex_none()
        .truncate()
        .text_color(rgb(mode_fg))
        .child(mode)
}

/// The editor grid occupies only the measured name area. During a resize
/// old cells may still be present; clip them here rather than painting a
/// rectangular metadata overlay over the rounded highlight.
pub(in crate::workspace_window) fn listing_name_area() -> Div {
    div()
        .relative()
        .flex()
        .items_center()
        .flex_1()
        .h_full()
        .min_w_0()
        .overflow_hidden()
}

/// Paint only cached, attested details in the space excluded from grid resizing.
/// Keep the empty reserved columns when an individual entry lacks metadata.
pub(in crate::workspace_window) fn listing_details(
    columns: DetailColumns,
    info: Option<(&fyler_core::fileinfo::FileInfo, &str, bool)>,
    palette: Palette,
    signal: RowSignal,
) -> gpui::Div {
    let [date_width, kind_width, size_width] = columns.widths();
    let cell_inset = if columns == DetailColumns::Compact {
        geometry::DETAIL_COMPACT_CELL_INSET
    } else {
        geometry::DETAIL_CELL_INSET
    };
    let cell = |width, text: String| {
        div()
            .w(px(width))
            .flex_none()
            .px(px(cell_inset))
            .truncate()
            .child(text)
    };
    div()
        .h_full()
        .w(px(columns.width()))
        .flex_none()
        .flex()
        .items_center()
        .overflow_hidden()
        .font_family(typography::UI_FAMILY)
        .text_size(px(typography::COMPACT_BODY))
        .text_color(rgb(palette.detail_text(signal)))
        .when_some(info, |meta, (info, name, directory)| {
            meta.child(
                cell(
                    date_width,
                    columns
                        .modified(info.modified.as_deref().unwrap_or_default())
                        .to_owned(),
                )
                .font_family(typography::MONO_FALLBACK),
            )
            .child(cell(kind_width, listing_kind(name, directory)))
            .child(
                cell(
                    size_width,
                    info.size
                        .map(fyler_core::fileinfo::human_readable_size)
                        .unwrap_or_default(),
                )
                .font_family(typography::MONO_FALLBACK)
                .text_right(),
            )
        })
}

pub(in crate::workspace_window) struct ListingIcon {
    pub image: Option<Arc<RenderImage>>,
    pub folder: Option<bool>, // Some(expanded) for directories, None for file types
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
        .when_some(decoration, |slot, ListingIcon { image, folder }| {
            if let Some(image) = image {
                slot.child(gpui::img(image).size(px(geometry::LIST_ICON_SIZE)))
            } else if let Some(expanded) = folder {
                slot.child(location_glyph(
                    crate::location_icons::folder(expanded),
                    color::FALLBACK_FOLDER,
                ))
            } else {
                slot.child(
                    div()
                        .w(px(geometry::FALLBACK_FILE_WIDTH))
                        .h(px(geometry::FALLBACK_FILE_HEIGHT))
                        .border_1()
                        .border_color(rgb(color::FALLBACK_FILE))
                        .rounded_sm(),
                )
            }
        })
        .when(signal.has_mark(), |slot| {
            slot.child(
                div()
                    .absolute()
                    .top(px(space::XS))
                    .right(px(geometry::MARK_END_INSET))
                    .size(px(geometry::MARK_SIZE))
                    .bg(rgb(palette.mark)),
            )
        })
}

pub(in crate::workspace_window) type GridTextRun = (u32, u32, gpui::SharedString, usize);

pub(in crate::workspace_window) fn grid_text_runs(
    runs: &[GridTextRun],
    width: f32,
    surface: u32,
) -> impl Iterator<Item = Div> + '_ {
    runs.iter().cloned().map(move |(fg, bg, text, cells)| {
        div()
            .flex_none()
            .w(px(cells as f32 * width))
            .whitespace_nowrap()
            .when(bg != surface, |run| run.bg(rgb(bg)))
            .text_color(rgb(fg))
            .child(text)
    })
}

pub(in crate::workspace_window) fn pane_shell(id: u64, focus: &gpui::FocusHandle) -> Stateful<Div> {
    div()
        .id(("workspace-pane", id))
        .track_focus(focus)
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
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
        .text_size(px(typography::GRID))
}

pub(in crate::workspace_window) fn anchor_sidebar(chrome: Palette, width: f32) -> Div {
    div()
        .w(px(width))
        .max_w(relative(geometry::ANCHOR_MAX_FRACTION))
        .h_full()
        .min_h_0()
        .flex_none()
        .flex()
        .flex_col()
        .overflow_hidden()
        .border_r_1()
        .border_color(rgb(chrome.structure))
        .bg(rgb(chrome.canvas))
        .pt_2()
        .text_size(px(typography::COMPACT_BODY))
}

pub(in crate::workspace_window) fn anchor_link(
    chrome: Palette,
    index: usize,
    label: &'static str,
    location: fyler_core::editor::AnchorLocation,
    selected: bool,
    focused: bool,
) -> Stateful<Div> {
    div()
        .id(("anchor-location", index))
        .relative()
        .px_3()
        .h(px(geometry::ROW_HEIGHT))
        .rounded(px(radius::ROW))
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .text_color(rgb(chrome.chrome_text(focused)))
        .when(selected && focused, |row| {
            row.text_color(rgb(chrome.tab_text()))
                .child(super::selection_surface(
                    chrome.tab,
                    chrome.focus,
                    space::SM,
                ))
        })
        .hover(|row| row.bg(rgb(chrome.tab)).text_color(rgb(chrome.tab_text())))
        .child(location_glyph(
            crate::location_icons::anchor(location),
            if selected && focused {
                chrome.tab_text()
            } else {
                chrome.canvas_text(false)
            },
        ))
        .child(div().min_w_0().truncate().child(label))
}

/// Paint original logical-coordinate glyphs directly, with no icon worker,
/// filesystem probe, font fallback or per-location texture cache.
fn location_glyph(outline: crate::location_icons::Outline, tint: u32) -> gpui::AnyElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let mut path = gpui::PathBuilder::stroke(px(geometry::LOCATION_ICON_STROKE))
                .with_style(gpui::PathStyle::Stroke(gpui::StrokeOptions {
                    line_width: geometry::LOCATION_ICON_STROKE,
                    line_cap: gpui::LineCap::Round,
                    line_join: gpui::LineJoin::Round,
                    ..Default::default()
                }));
            let at = |(x, y)| gpui::point(bounds.origin.x + px(x), bounds.origin.y + px(y));
            for &stroke in outline {
                let Some((&first, rest)) = stroke.split_first() else {
                    continue;
                };
                path.move_to(at(first));
                if rest.last() == Some(&first) {
                    for &next in &rest[..rest.len() - 1] {
                        path.line_to(at(next));
                    }
                    path.close();
                } else {
                    for &next in rest {
                        path.line_to(at(next));
                    }
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, rgb(tint));
            }
        },
    )
    .size(px(geometry::ANCHOR_ICON))
    .flex_none()
    .into_any_element()
}
