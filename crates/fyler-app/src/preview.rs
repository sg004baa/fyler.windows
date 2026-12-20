//! A lease ties a read-only request to the active pane and baseline.
//! Every change, including A -> B -> A, invalidates prior responses.
use fyler_core::PaneId;
pub(super) mod syntax;
use std::{
    path::PathBuf,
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
        // Give raster decoding time to finish before the old texture expires.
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
