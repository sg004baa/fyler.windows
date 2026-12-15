//! Window ownership is a projection of the single runtime tab list. Moving
//! never closes a pane, copies its buffers or reallocates its identity.
use fyler_core::{PaneId, PaneLayout, pane::Tab};
use std::collections::BTreeSet;

#[derive(Default)]
pub struct Placement {
    pub detached: BTreeSet<PaneId>,
    pub primary: Option<PaneId>,
    pub secondary: Option<PaneId>,
}

pub struct View {
    pub layout: PaneLayout,
    pub active: PaneId,
}

fn view(tabs: Vec<Tab>, active: PaneId, previous: Option<PaneId>) -> Option<View> {
    let first = tabs.first()?.active;
    let layout = PaneLayout::from_tabs(tabs)?;
    let owner = if layout.contains(active) {
        active
    } else {
        previous.filter(|p| layout.contains(*p)).unwrap_or(first)
    };
    Some(View {
        layout,
        active: owner,
    })
}

impl Placement {
    pub fn move_tab(&mut self, layout: &PaneLayout, id: PaneId) -> bool {
        if !layout.contains(id) {
            return false;
        }
        let members = layout.visible(id).leaves();
        if self.detached.contains(&id) {
            self.detached.retain(|p| !members.contains(p));
        } else {
            if !layout
                .leaves()
                .iter()
                .any(|p| !self.detached.contains(p) && !members.contains(p))
            {
                return false;
            }
            self.detached.extend(members);
        }
        true
    }
    pub fn project(&mut self, layout: &PaneLayout, active: PaneId) -> Option<(View, Option<View>)> {
        let tabs = match layout {
            PaneLayout::Tabs(tabs) => tabs.clone(),
            _ => vec![Tab {
                layout: layout.clone(),
                active,
            }],
        };
        let (mut secondary, mut primary): (Vec<_>, Vec<_>) = tabs
            .into_iter()
            .partition(|t| t.layout.leaves().iter().any(|p| self.detached.contains(p)));
        if primary.is_empty() {
            primary = std::mem::take(&mut secondary);
        }
        let a = view(primary, active, self.primary)?;
        let b = view(secondary, active, self.secondary);
        self.detached = b.iter().flat_map(|v| v.layout.leaves()).collect();
        self.primary = Some(a.active);
        self.secondary = b.as_ref().map(|v| v.active);
        Some((a, b))
    }
}

/// Work in physical coordinates to recover the saved origin, then convert
/// back to this monitor's current logical space. Keep the title bar reachable
/// even if the taskbar, scale or available resolution changed.
pub fn fit_axis(saved: Option<(f32, f32)>, size: f32, start: f32, extent: f32) -> (f32, f32) {
    let size = size.clamp(1., extent.max(1.));
    let margin = (extent - size).max(0.);
    let preferred = saved
        .map(|(origin, scale)| origin * scale)
        .filter(|x| x.is_finite())
        .unwrap_or(start + margin / 2.);
    (preferred.clamp(start, start + margin), size)
}

#[cfg(test)]
mod tests {
    #[test]
    fn restore_negative_origins_after_dpi_change_and_clamp_to_work_area() {
        assert_eq!(
            fit_axis(Some((-900., 1.5 / 1.25)), 600., -1536., 1536.),
            (-1080., 600.)
        );
        assert_eq!(fit_axis(Some((-900., 1.5)), 2000., 0., 1200.), (0., 1200.));
        assert_eq!(fit_axis(Some((800., 1.)), 600., 10., 1000.), (410., 600.));
        assert_eq!(fit_axis(None, 400., 10., 1000.), (310., 400.));
    }

    use super::*;
    use fyler_core::pane::SplitDirection;
    #[test]
    fn every_live_pane_has_one_owner_even_on_split_or_close() {
        let [a, b, c, d] = [1, 2, 3, 4].map(PaneId::new);
        let layout = PaneLayout::Leaf(a)
            .with_tab(a, b)
            .unwrap()
            .with_tab(b, c)
            .unwrap();
        let mut p = Placement::default();
        p.project(&layout, b).unwrap();
        assert!(p.move_tab(&layout, b));
        let split = layout.split(b, SplitDirection::Vertical, d).unwrap();
        let (main, child) = p.project(&split, d).unwrap();
        assert_eq!(main.layout.leaves(), [a, c]);
        let child = child.unwrap();
        assert_eq!(child.layout.leaves(), [b, d]);
        assert_eq!(child.active, d);
        assert!(p.move_tab(&split, c));
        assert!(!p.move_tab(&split, a));
        assert!(p.move_tab(&split, d));
        let (main, child) = p.project(&split, d).unwrap();
        assert_eq!(main.layout.leaves(), [a, b, d]);
        assert_eq!(child.unwrap().layout.leaves(), [c]);
        let left = split.close(c).unwrap();
        assert!(p.project(&left, d).unwrap().1.is_none());
        assert!(p.detached.is_empty());
    }

    #[test]
    fn closing_last_primary_tab_returns_survivors_without_teardown() {
        let [a, b] = [1, 2].map(PaneId::new);
        let layout = PaneLayout::Leaf(a).with_tab(a, b).unwrap();
        let mut p = Placement::default();
        assert!(p.move_tab(&layout, b));
        assert!(p.project(&layout, b).unwrap().1.is_some());
        let (main, child) = p.project(&layout.close(a).unwrap(), b).unwrap();
        assert!(child.is_none());
        assert_eq!(main.active, b);
        assert!(!p.move_tab(&main.layout, b));
    }
}
