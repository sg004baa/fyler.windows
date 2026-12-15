//! A lease ties a read-only request to the active pane and baseline.
//! Every change, including A -> B -> A, invalidates prior responses.
use fyler_core::PaneId;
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
#[cfg(test)]
mod tests {
    use super::*;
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
