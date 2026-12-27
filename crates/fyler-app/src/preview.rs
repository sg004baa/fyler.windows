//! A lease ties a read-only request to the active pane and baseline.
//! Every change, including A -> B -> A, invalidates prior responses.
use fyler_core::{
    EditorCommand, EditorEngine, EditorLine, PaneId,
    editor::Mode,
    grammar::{PrefixParse, split_id_prefix, split_indent},
};
pub(super) mod syntax;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Target {
    pub pane: PaneId,
    pub root: PathBuf,
    pub revision: u64,
    pub line: usize,
}
#[derive(Clone, Copy)]
pub(crate) enum BrowseDirection {
    Previous,
    Next,
}

/// Last queued row for this exact listing, since repeated keys may arrive
/// faster than Neovim publishes its next cursor snapshot.
pub(crate) struct BrowseCursor {
    pane: PaneId,
    root: PathBuf,
    changedtick: u64,
    line: usize,
}

fn adjacent_entry(lines: &[EditorLine], start: usize, direction: BrowseDirection) -> Option<usize> {
    fn entry(line: &EditorLine) -> bool {
        let PrefixParse::WithId { rest, .. } = split_id_prefix(&line.text) else {
            return false;
        };
        let (_, name) = split_indent(rest);
        !name.is_empty()
    }
    match direction {
        BrowseDirection::Previous => lines.get(..start)?.iter().rposition(entry),
        BrowseDirection::Next => {
            let next = start.checked_add(1)?;
            lines
                .get(next..)?
                .iter()
                .position(entry)
                .map(|offset| next + offset)
        }
    }
}

pub(crate) fn browse_entry(
    engine: &dyn EditorEngine,
    pane: PaneId,
    root: &Path,
    queued: Option<&BrowseCursor>,
    fixed: Option<&Target>,
    direction: BrowseDirection,
) -> Option<BrowseCursor> {
    let snapshot = engine.snapshot();
    if snapshot.dirty || snapshot.mode != Mode::Normal {
        return None;
    }
    let start = if let Some(queued) = queued.filter(|queued| {
        queued.pane == pane && queued.root == root && queued.changedtick == snapshot.changedtick
    }) {
        queued.line
    } else if let Some(fixed) = fixed {
        if fixed.pane != pane || fixed.root != root || fixed.revision != snapshot.revision {
            return None;
        }
        fixed.line
    } else {
        snapshot.cursor.line
    };
    let line = adjacent_entry(&snapshot.lines, start, direction)?;
    // Move only the cursor: a user remap for j or k must never execute.
    engine.send(EditorCommand::SetCursorLine(line)).ok()?;
    Some(BrowseCursor {
        pane,
        root: root.to_path_buf(),
        changedtick: snapshot.changedtick,
        line,
    })
}

pub struct Lease {
    pub target: Option<Target>,
    pub serial: u64,
    pub cancel: Arc<AtomicBool>,
}
impl Default for Lease {
    fn default() -> Self {
        // A tab can migrate while its old window still has a request in flight.
        // Give each newly created preview a separate generation range.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            target: None,
            serial: NEXT.fetch_add(1, Ordering::Relaxed) << 32,
            cancel: Default::default(),
        }
    }
}
impl Lease {
    pub fn change(&mut self, next: Option<Target>, force: bool) -> bool {
        if !force && self.target == next {
            return false;
        }
        self.cancel.store(true, Ordering::Release);
        self.cancel = Arc::default();
        self.target = next;
        self.serial = self.serial.wrapping_add(1);
        true
    }
    pub fn current(&self, serial: u64) -> bool {
        self.target.is_some() && self.serial == serial
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}
/// The actual request starts immediately. Brief loads show only a
/// click-blocking transparent scrim, avoiding a transient full-size panel
/// and "Reading…" label before fitting the returned image.
pub(crate) const WAIT_HINT_DELAY: std::time::Duration = std::time::Duration::from_millis(180);
pub(crate) fn wait_hint_due(started: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(started) >= WAIT_HINT_DELAY
}

/// Cap how long a picture can be displayed from the start of the read
/// that authorized it, not from delivery to a busy GUI/render callback.
#[derive(Clone, Copy)]
pub struct Freshness {
    pub serial: u64,
    until: std::time::Instant,
}
impl Freshness {
    pub fn new(serial: u64, started: std::time::Instant) -> Self {
        Self {
            serial,
            until: started + std::time::Duration::from_secs(3),
        }
    }
    pub fn valid(self, now: std::time::Instant) -> bool {
        now < self.until
    }
    pub fn refresh_after(self, now: std::time::Instant) -> std::time::Duration {
        self.refresh_with_lead(now, 500)
    }
    pub fn refresh_bitmap_after(self, now: std::time::Instant) -> std::time::Duration {
        // Give raster/PDF decoding time to finish before the old texture expires.
        // The authorization deadline itself is unchanged.
        self.refresh_with_lead(now, 1500)
    }
    fn refresh_with_lead(self, now: std::time::Instant, lead_ms: u64) -> std::time::Duration {
        (self.until - std::time::Duration::from_millis(lead_ms)).saturating_duration_since(now)
    }
    pub fn expires_after(self, now: std::time::Instant) -> std::time::Duration {
        self.until.saturating_duration_since(now)
    }
}

/// At base zoom, contain the whole image without upscaling. Zoomed images use a scroll viewport.
pub fn bitmap_popup_image_size(
    width: u32,
    height: u32,
    available: (f32, f32),
    zoom: i8,
) -> (f32, f32) {
    let width = width.max(1) as f32;
    let height = height.max(1) as f32;
    let fit = (available.0 / width).min(available.1 / height).min(1.);
    let scale = fit * 1.25_f32.powi(i32::from(zoom));
    (width * scale, height * scale)
}

// The viewport is virtual: these coordinates describe all page slots,
// while the renderer owns at most three actual page textures.
pub fn visible_page(offset: f32, viewport: f32, slot: f32, pages: u32) -> u32 {
    if !offset.is_finite() || !slot.is_finite() || slot <= 0.0 || pages == 0 {
        return 0;
    }
    (((-offset + viewport.clamp(0., slot) / 2.) / slot).floor() as u32).min(pages - 1)
}
pub fn jump(text: &str, pages: u32) -> Option<u32> {
    text.parse::<u32>()
        .ok()?
        .checked_sub(1)
        .filter(|p| *p < pages)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_navigation_includes_directories_and_skips_unbound_rows() {
        use BrowseDirection::{Next, Previous};
        let listing = [
            "/1 root.png",
            "/2 folder/",
            "/3 \tinside.jpg",
            "",
            "unbound",
            "/4 closed/",
            "/5 final.pdf",
        ]
        .map(EditorLine::new);
        assert_eq!(adjacent_entry(&listing, 0, Next), Some(1));
        assert_eq!(adjacent_entry(&listing, 1, Next), Some(2));
        assert_eq!(adjacent_entry(&listing, 2, Next), Some(5));
        assert_eq!(adjacent_entry(&listing, 5, Next), Some(6));
        assert_eq!(adjacent_entry(&listing, 6, Previous), Some(5));
        assert_eq!(adjacent_entry(&listing, 5, Previous), Some(2));
        assert_eq!(adjacent_entry(&listing, 2, Previous), Some(1));
        assert_eq!(adjacent_entry(&listing, 1, Previous), Some(0));
        assert_eq!(adjacent_entry(&listing, 0, Previous), None);
        assert_eq!(adjacent_entry(&listing, 6, Next), None);
    }

    #[tokio::test]
    #[ignore = "requires Neovim; uses real cursor movement even with j and k remapped"]
    async fn preview_browse_coalesces_keys_and_moves_only_the_real_cursor() -> anyhow::Result<()> {
        use BrowseDirection::{Next, Previous};
        use anyhow::Context;
        use fyler_core::keymap::{default_leader, resolve_bindings};
        use fyler_engine_nvim::{NvimConfig, NvimEngine};
        use std::time::Duration;

        let exe = std::env::var_os("FYLER_NVIM_EXE").context("FYLER_NVIM_EXE")?;
        let root = std::env::current_dir()?;
        let mut config = NvimConfig::new(exe.into(), root.clone());
        let (bindings, warnings) = resolve_bindings(
            default_leader(),
            &[("j".into(), "undo".into()), ("k".into(), "refresh".into())],
        );
        assert!(warnings.is_empty());
        config.bindings = bindings;
        let (engine, _events) = NvimEngine::start(config).await?;
        let lines = [
            "/1 first.txt",
            "/2 directory/",
            "/3 \tsecond.txt",
            "/4 third.png",
        ]
        .map(EditorLine::new)
        .to_vec();
        engine.set_initial_lines(lines.clone())?;
        let wait = Duration::from_secs(3);
        tokio::time::timeout(wait, async {
            while engine.snapshot().lines.as_ref() != lines {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let pane = PaneId::new(1);
        let first = browse_entry(engine.as_ref(), pane, &root, None, None, Next)
            .context("first preview destination")?;
        let second = browse_entry(engine.as_ref(), pane, &root, Some(&first), None, Next)
            .context("second preview destination without waiting for redraw")?;
        let third = browse_entry(engine.as_ref(), pane, &root, Some(&second), None, Next)
            .context("third preview destination without waiting for redraw")?;
        assert_eq!((first.line, second.line, third.line), (1, 2, 3));
        assert!(browse_entry(engine.as_ref(), pane, &root, Some(&third), None, Next).is_none());
        tokio::time::timeout(wait, async {
            while engine.snapshot().cursor.line != 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        let previous = browse_entry(engine.as_ref(), pane, &root, Some(&third), None, Previous)
            .context("previous preview destination")?;
        assert_eq!(previous.line, 2);
        tokio::time::timeout(wait, async {
            while engine.snapshot().cursor.line != 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(engine.snapshot().lines.as_ref(), lines);
        assert!(!engine.snapshot().dirty);
        Ok(())
    }

    #[test]
    fn fast_preview_requests_need_no_transient_progress_panel() {
        let now = std::time::Instant::now();
        assert!(!wait_hint_due(now, now));
        assert!(!wait_hint_due(
            now,
            now + WAIT_HINT_DELAY - std::time::Duration::from_millis(1)
        ));
        assert!(wait_hint_due(now, now + WAIT_HINT_DELAY));
    }

    #[test]
    fn slow_delivery_cannot_renew_the_content_lease() {
        use std::time::{Duration, Instant};
        let at = Instant::now();
        let lease = Freshness::new(20, at);
        assert_eq!(lease.serial, 20);
        assert!(lease.valid(at + Duration::from_millis(2999)));
        assert!(!lease.valid(at + Duration::from_secs(3)));
        assert_eq!(
            lease.refresh_after(at + Duration::from_millis(2200)),
            Duration::from_millis(300)
        );
        assert_eq!(
            lease.refresh_after(at + Duration::from_millis(2900)),
            Duration::ZERO
        );
        assert_eq!(
            lease.expires_after(at + Duration::from_millis(2900)),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn bitmap_popups_fit_both_axes_and_do_not_enlarge_small_images() {
        assert_eq!(
            bitmap_popup_image_size(800, 1200, (900., 600.), 0),
            (400., 600.)
        );
        assert_eq!(
            bitmap_popup_image_size(1200, 800, (600., 700.), 0),
            (600., 400.)
        );
        assert_eq!(
            bitmap_popup_image_size(100, 80, (600., 700.), 0),
            (100., 80.)
        );
        assert_eq!(
            bitmap_popup_image_size(800, 1200, (900., 600.), 1),
            (500., 750.)
        );
    }

    #[test]
    fn bitmaps_refresh_earlier_without_extending_authorization() {
        use std::time::{Duration, Instant};
        let at = Instant::now();
        let lease = Freshness::new(20, at);
        assert_eq!(lease.refresh_bitmap_after(at), Duration::from_millis(1500));
        assert_eq!(lease.refresh_after(at), Duration::from_millis(2500));
        assert!(!lease.valid(at + Duration::from_secs(3)));
    }

    #[test]
    fn continuous_pdf_selects_the_visible_page_and_checks_one_based_jumps() {
        assert_eq!(visible_page(0., 300., 500., 50), 0);
        assert_eq!(visible_page(-349., 300., 500., 50), 0);
        assert_eq!(visible_page(-350., 300., 500., 50), 1);
        assert_eq!(visible_page(-1500., 300., 500., 50), 3);
        assert_eq!(visible_page(-9999., 300., 500., 4), 3);
        assert_eq!(jump("1", 4), Some(0));
        assert_eq!(jump("4", 4), Some(3));
        for invalid in ["0", "5", "", "12345678901234"] {
            assert_eq!(jump(invalid, 4), None);
        }
    }

    #[test]
    fn switching_back_or_refreshing_access_does_not_revive_a_stale_result() {
        let target = Target {
            pane: PaneId::new(1),
            root: "root".into(),
            revision: 2,
            line: 10,
        };
        let mut lease = Lease::default();
        assert!(lease.change(Some(target.clone()), false));
        let first = lease.serial;
        let cancel = lease.cancel.clone();
        assert!(!lease.change(Some(target.clone()), false));
        assert!(lease.current(first));
        lease.change(
            Some(Target {
                line: 11,
                ..target.clone()
            }),
            false,
        );
        assert!(cancel.load(Ordering::Acquire));
        lease.change(Some(target.clone()), false);
        assert!(!lease.current(first));
        let previous = lease.serial;
        assert!(lease.change(Some(target), true));
        assert!(!lease.current(previous));
        let revoked = lease.serial;
        assert!(lease.change(None, false));
        assert!(!lease.current(revoked));
    }
}
