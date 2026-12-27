//! Window ownership is a projection of the single runtime tab list. Moving
//! never closes a pane, copies its buffers or reallocates its identity.
#[cfg(any(test, all(windows, target_env = "msvc")))]
use fyler_core::pane::Tab;
use fyler_core::{PaneId, PaneLayout};
use std::collections::BTreeSet;

#[cfg(any(test, all(windows, target_env = "msvc")))]
#[derive(Default)]
pub struct Placement {
    pub detached: BTreeSet<PaneId>,
    pub primary: Option<PaneId>,
    pub secondary: Option<PaneId>,
}

#[cfg(any(test, all(windows, target_env = "msvc")))]
pub struct View {
    pub layout: PaneLayout,
    pub active: PaneId,
}

#[cfg(any(test, all(windows, target_env = "msvc")))]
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

#[cfg(any(test, all(windows, target_env = "msvc")))]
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
    pub fn inherit_new_tabs(
        &mut self,
        previous: &PaneLayout,
        next: &PaneLayout,
        source: PaneId,
        tabs: &[PaneId],
    ) {
        if !previous.contains(source)
            || !previous
                .visible(source)
                .leaves()
                .iter()
                .any(|p| self.detached.contains(p))
        {
            return;
        }
        let old = previous.leaves();
        for &tab in tabs {
            if next.contains(tab) {
                let fresh = next.visible(tab).leaves();
                if fresh.iter().all(|pane| !old.contains(pane)) {
                    self.detached.extend(fresh);
                }
            }
        }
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

/// Partition by whole tabs just as the HWND projection does. If the
/// primary's last tab has closed, the remaining tabs become primary.
pub fn tab_scope(
    layout: &PaneLayout,
    source: PaneId,
    detached: &BTreeSet<PaneId>,
) -> Option<BTreeSet<PaneId>> {
    if !layout.contains(source) {
        return None;
    }
    let PaneLayout::Tabs(tabs) = layout else {
        return Some(layout.leaves().into_iter().collect());
    };
    let owner = |layout: &PaneLayout| layout.leaves().iter().any(|p| detached.contains(p));
    let issuing = owner(layout.visible(source));
    Some(
        tabs.iter()
            .filter(|t| owner(&t.layout) == issuing)
            .flat_map(|t| t.layout.leaves())
            .collect(),
    )
}

pub fn change_tab_in_window(
    layout: &mut PaneLayout,
    source: PaneId,
    scope: &BTreeSet<PaneId>,
    forward: bool,
    reorder: bool,
) -> Option<PaneId> {
    let PaneLayout::Tabs(tabs) = layout else {
        return None;
    };
    let slots: Vec<_> = tabs
        .iter()
        .enumerate()
        .filter_map(|(i, t)| scope.contains(&t.active).then_some(i))
        .collect();
    if slots.len() < 2 {
        return None;
    }
    let here = slots
        .iter()
        .position(|&i| tabs[i].layout.contains(source))?;
    tabs[slots[here]].active = source;
    let target = if forward {
        (here + 1) % slots.len()
    } else {
        (here + slots.len() - 1) % slots.len()
    };
    if !reorder {
        return Some(tabs[slots[target]].active);
    }
    if target > here {
        for i in here..target {
            tabs.swap(slots[i], slots[i + 1]);
        }
    } else {
        for i in (target..here).rev() {
            tabs.swap(slots[i], slots[i + 1]);
        }
    }
    Some(source)
}

/// Work in physical coordinates to recover the saved origin, then convert
/// back to this monitor's current logical space. Keep the title bar reachable
/// even if the taskbar, scale or available resolution changed.
#[cfg(any(test, all(windows, target_env = "msvc")))]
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
    fn tab_order_wraps_within_its_native_window_and_leaves_other_slots() {
        let [a, b, c, d, e] = [1, 2, 3, 4, 5].map(PaneId::new);
        let mut layout = PaneLayout::Leaf(a)
            .with_tab(a, b)
            .unwrap()
            .with_tab(b, c)
            .unwrap()
            .with_tab(c, d)
            .unwrap()
            .split(b, SplitDirection::Vertical, e)
            .unwrap();
        let scope = tab_scope(&layout, e, &BTreeSet::from([b, d])).unwrap();
        assert_eq!(scope, BTreeSet::from([b, d, e]));
        assert_eq!(
            change_tab_in_window(&mut layout, e, &scope, false, false),
            Some(d)
        );
        assert_eq!(
            change_tab_in_window(&mut layout, e, &scope, false, true),
            Some(e)
        );
        assert_eq!(layout.leaves(), [a, d, c, b, e]);
        let one = tab_scope(&layout, a, &BTreeSet::from([b, c, d, e])).unwrap();
        assert_eq!(
            change_tab_in_window(&mut layout, a, &one, true, false),
            None
        );
        let book = crate::session::WindowBook::default();
        book.project(BTreeSet::from([b, d]), false);
        assert_eq!(book.tab_scope(&layout, e), Some(scope));
        book.project(BTreeSet::from([b, d]), true);
        assert_eq!(book.tab_scope(&layout, e).unwrap().len(), 5);
    }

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

#[cfg(test)]
#[test]
fn new_tabs_inherit_the_existing_window_without_moving_old_tabs() {
    let [a, b, c, fresh, nonexistent] = [1, 2, 3, 4, 5].map(PaneId::new);
    let before = PaneLayout::leaf(a)
        .with_tab(a, b)
        .unwrap()
        .with_tab(b, c)
        .unwrap();
    let after = before.with_tab(b, fresh).unwrap();
    let mut placement = Placement::default();
    assert!(placement.move_tab(&before, b));
    placement.inherit_new_tabs(&before, &after, a, &[fresh]);
    placement.inherit_new_tabs(&before, &after, nonexistent, &[fresh]);
    assert_eq!(placement.detached, BTreeSet::from([b]));
    placement.inherit_new_tabs(&before, &after, b, &[a, c, fresh, nonexistent]);
    let (primary, detached) = placement.project(&after, fresh).unwrap();
    assert_eq!(placement.detached, BTreeSet::from([b, fresh]));
    assert_eq!(primary.layout.leaves(), [a, c]);
    assert_eq!(detached.unwrap().active, fresh);
}
