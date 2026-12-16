//! A Quiet surfaces and B Signal roles for the normal GPUI editor listing.
//! No GPUI objects here: palette/contrast and role precedence are testable
//! without starting a native window or changing the Neovim highlight state.

use fyler_core::grid::GridColors;

const STOCK_FOREGROUND: u32 = 0xe0e2ea;
const STOCK_BACKGROUND: u32 = 0x14161b;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowSignal {
    Plain,
    Cursor,
    Mark,
    CursorAndMark,
}

impl RowSignal {
    pub(crate) const fn new(cursor: bool, marked: bool) -> Self {
        match (cursor, marked) {
            (false, false) => Self::Plain,
            (true, false) => Self::Cursor,
            (false, true) => Self::Mark,
            (true, true) => Self::CursorAndMark,
        }
    }

    pub(crate) const fn has_cursor(self) -> bool {
        matches!(self, Self::Cursor | Self::CursorAndMark)
    }

    pub(crate) const fn has_mark(self) -> bool {
        matches!(self, Self::Mark | Self::CursorAndMark)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub canvas: u32,
    pub workspace: u32,
    pub header: u32,
    pub tab: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub focus: u32,
    pub mark: u32,
    cursor_row: u32,
    marked_row: u32,
}

impl Palette {
    const DARK: Self = Self {
        canvas: 0x181a1c,
        workspace: 0x1c1e20,
        header: 0x202225,
        tab: 0x292c2f,
        border: 0x303337,
        text: 0xe9e8e4,
        muted: 0xaaaeb1,
        focus: 0x86bdc4,
        mark: 0xe8b17b,
        cursor_row: 0x243940,
        marked_row: 0x2b2824,
    };

    const LIGHT: Self = Self {
        canvas: 0xf2f0eb,
        workspace: 0xfbf9f5,
        header: 0xeeece7,
        tab: 0xe4e2dc,
        border: 0xcecbc5,
        text: 0x24272a,
        muted: 0x5a6064,
        focus: 0x22646c,
        mark: 0x87491f,
        cursor_row: 0xddedef,
        marked_row: 0xf5ece1,
    };

    pub(crate) fn for_grid(defaults: GridColors) -> Self {
        let light = defaults.background.is_some_and(|bg| luminance(bg) > 0.45);
        let base = if light { Self::LIGHT } else { Self::DARK };
        let stock = matches!(
            (defaults.foreground, defaults.background),
            (Some(STOCK_FOREGROUND), Some(STOCK_BACKGROUND))
                | (Some(STOCK_BACKGROUND), Some(STOCK_FOREGROUND))
        );
        if stock {
            return base;
        }
        let Some(bg) = defaults.background else {
            return if let Some(text) = defaults.foreground {
                Self {
                    text,
                    muted: readable_muted(text, base.workspace),
                    ..base
                }
            } else {
                base
            };
        };
        let text = defaults.foreground.unwrap_or(base.text);
        let header = mix(bg, base.header, 0.72);
        let focus = role_contrast(base.focus, header, if light { 0x144e55 } else { 0xa6e7ed });
        let mark = role_contrast(base.mark, bg, if light { 0x6c3815 } else { 0xffc998 });
        Self {
            canvas: mix(bg, base.canvas, 0.72),
            workspace: bg,
            header,
            tab: mix(bg, base.tab, 0.72),
            border: mix(bg, base.border, 0.72),
            text,
            muted: readable_muted(text, bg),
            focus,
            mark,
            cursor_row: mix(bg, focus, 0.16),
            marked_row: mix(bg, mark, 0.09),
        }
    }

    pub(crate) fn chrome_text(self, active: bool) -> u32 {
        let preferred = if active { self.text } else { self.muted };
        if contrast(preferred, self.header) >= 4.5 {
            preferred
        } else {
            contrasting_gray(self.header)
        }
    }

    pub(crate) fn row(self, signal: RowSignal) -> u32 {
        match signal {
            RowSignal::Plain => self.workspace,
            RowSignal::Cursor | RowSignal::CursorAndMark => self.cursor_row,
            RowSignal::Mark => self.marked_row,
        }
    }

    pub(crate) fn cell(
        self,
        attributes: GridColors,
        row: RowSignal,
        pane_focused: bool,
        block_cursor: bool,
    ) -> (u32, u32) {
        if block_cursor && pane_focused && row.has_cursor() && attributes == GridColors::default() {
            return (contrasting_gray(self.focus), self.focus);
        }
        let mut fg =
            attributes
                .foreground
                .unwrap_or(if pane_focused { self.text } else { self.muted });
        // Never paint over Neovim's explicit highlights (search, Visual,
        // diagnostics, etc.). A reversed semantic cell likewise keeps its
        // normal background before the existing inversion.
        let proposed = self.row(row);
        let mut bg = attributes.background.unwrap_or_else(|| {
            if !attributes.reverse
                && (proposed == self.workspace
                    || contrast(fg, proposed) >= contrast(fg, self.workspace).min(4.5))
            {
                proposed
            } else {
                self.workspace
            }
        });
        if attributes.reverse ^ block_cursor {
            std::mem::swap(&mut fg, &mut bg);
        }
        (fg, bg)
    }
}

/// Screen-to-buffer offsets can be misleading after local folds or a
/// horizontal scroll. A marker is safe only beside the exact drawn name.
pub(crate) fn draws_exact_name(cells: &[fyler_core::grid::GridCell], line: &str) -> bool {
    let fyler_core::grammar::PrefixParse::WithId { rest, .. } =
        fyler_core::grammar::split_id_prefix(line)
    else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let shown: String = cells.iter().map(|cell| cell.text.as_ref()).collect();
    shown
        .trim_start_matches(' ')
        .strip_prefix(rest)
        .is_some_and(|tail| tail.bytes().all(|b| b == b' '))
}

fn mix(a: u32, b: u32, weight: f64) -> u32 {
    [16, 8, 0].into_iter().fold(0, |rgb, shift| {
        let channel = |color: u32| f64::from((color >> shift) & 0xff);
        let amount = (channel(a) * (1.0 - weight) + channel(b) * weight).round() as u32;
        rgb | (amount << shift)
    })
}

fn luminance(color: u32) -> f64 {
    [16, 8, 0]
        .into_iter()
        .zip([0.2126, 0.7152, 0.0722])
        .map(|(shift, weight)| {
            let v = f64::from((color >> shift) & 0xff) / 255.0;
            weight
                * if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
        })
        .sum()
}

fn contrast(a: u32, b: u32) -> f64 {
    let a = luminance(a);
    let b = luminance(b);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

fn contrasting_gray(bg: u32) -> u32 {
    if contrast(0xffffff, bg) > contrast(0, bg) {
        0xffffff
    } else {
        0
    }
}

fn role_contrast(color: u32, bg: u32, alternate: u32) -> u32 {
    if contrast(color, bg) >= 3.0 {
        color
    } else if contrast(alternate, bg) >= 3.0 {
        alternate
    } else {
        contrasting_gray(bg)
    }
}

fn readable_muted(text: u32, bg: u32) -> u32 {
    let muted = mix(text, bg, 0.24);
    if contrast(muted, bg) >= 4.5 {
        muted
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_dark_keeps_quiet_surface_and_independent_roles() {
        let p = Palette::for_grid(GridColors {
            foreground: Some(STOCK_FOREGROUND),
            background: Some(STOCK_BACKGROUND),
            reverse: false,
        });
        assert_eq!(
            (p.canvas, p.workspace, p.header, p.border),
            (0x181a1c, 0x1c1e20, 0x202225, 0x303337)
        );
        assert_eq!((p.focus, p.mark), (0x86bdc4, 0xe8b17b));
        assert_eq!(p.chrome_text(false), 0xaaaeb1);
        assert_eq!(p.tab, 0x292c2f);
        let cursor = RowSignal::new(true, false);
        let mark = RowSignal::new(false, true);
        let both = RowSignal::new(true, true);
        assert_ne!(
            p.cell(GridColors::default(), cursor, true, false),
            p.cell(GridColors::default(), mark, true, false)
        );
        assert_eq!(p.row(cursor), p.row(both));
        assert_eq!(p.cell(GridColors::default(), both, true, true).1, p.focus);
        assert!(!cursor.has_mark() && !mark.has_cursor() && both.has_cursor() && both.has_mark());
        assert!(contrast(p.focus, p.header) >= 3.0);
        assert!(contrast(p.mark, p.row(both)) >= 3.0);
        assert!(contrast(p.muted, p.workspace) >= 4.5);
    }

    #[test]
    fn verifies_real_drawn_name_before_painting_a_mark() {
        let visible = [fyler_core::grid::GridCell {
            text: " 確認.txt  ".into(),
            highlight: 0,
        }];
        assert!(draws_exact_name(&visible, "/7 確認.txt"));
        assert!(!draws_exact_name(&visible, "/8 folded-neighbor.txt"));
        assert!(!draws_exact_name(&visible, "/9 確認"));
        assert!(!draws_exact_name(&visible, "確認.txt"));
    }

    #[test]
    fn editor_colors_win_over_tints_and_a_light_override_is_readable() {
        let custom = GridColors {
            foreground: Some(0x21252b),
            background: Some(0xf8fcfb),
            reverse: false,
        };
        let p = Palette::for_grid(custom);
        assert_eq!(p.workspace, 0xf8fcfb);
        assert_eq!(
            p.cell(GridColors::default(), RowSignal::Plain, true, false),
            (0x21252b, 0xf8fcfb)
        );
        let semantic = GridColors {
            foreground: Some(0x101020),
            background: Some(0xedc645),
            reverse: false,
        };
        assert_eq!(
            p.cell(semantic, RowSignal::CursorAndMark, false, false),
            (0x101020, 0xedc645)
        );
        assert_eq!(
            p.cell(semantic, RowSignal::CursorAndMark, true, true),
            (0xedc645, 0x101020)
        );
        assert!(contrast(p.chrome_text(true), p.header) >= 4.5);
        assert!(contrast(p.focus, p.header) >= 3.0);
        assert!(contrast(p.mark, p.workspace) >= 3.0);
    }
}
