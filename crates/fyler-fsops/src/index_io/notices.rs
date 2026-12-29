//! A bounded, in-session notification bridge. Pending paths coalesce until
//! the sole worker atomically takes them; uncertainty is sticky and fails closed.
use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

const CAPACITY: usize = 16_384;

#[derive(Clone)]
pub struct IndexLease {
    source: Arc<AtomicU64>,
    healthy: Arc<AtomicBool>,
    expected: u64,
}
impl IndexLease {
    /// A pending known change retires an epoch, not the entire watch.
    /// A gap, overflow or retired watcher remains unhealthy and fails closed.
    pub fn healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
    pub fn current(&self) -> bool {
        self.healthy.load(Ordering::Acquire) && self.source.load(Ordering::Acquire) == self.expected
    }
}
pub(super) struct Notices {
    epoch: Arc<AtomicU64>,
    healthy: Arc<AtomicBool>,
    state: Mutex<State>,
    wake: Option<std::thread::Thread>,
}
impl Default for Notices {
    fn default() -> Self {
        Self {
            epoch: Arc::default(),
            healthy: Arc::new(AtomicBool::new(true)),
            state: Mutex::default(),
            wake: None,
        }
    }
}
#[derive(Default)]
struct State {
    pending: BTreeSet<PathBuf>,
    error: Option<&'static str>,
}
impl Notices {
    pub(super) fn waking_current_thread() -> Self {
        Self {
            wake: Some(std::thread::current()),
            ..Self::default()
        }
    }

    fn wake_worker(&self) {
        if let Some(worker) = &self.wake {
            worker.unpark();
        }
    }

    pub(super) fn lease(&self) -> IndexLease {
        IndexLease {
            source: self.epoch.clone(),
            healthy: self.healthy.clone(),
            expected: self.epoch.load(Ordering::Acquire),
        }
    }

    pub(super) fn record(&self, paths: Result<Vec<PathBuf>, &'static str>) {
        let Ok(mut state) = self.state.lock() else {
            self.healthy.store(false, Ordering::Release);
            self.epoch.fetch_add(1, Ordering::AcqRel);
            self.wake_worker();
            return;
        };
        self.epoch.fetch_add(1, Ordering::AcqRel);
        match paths {
            Err(error) => {
                if state.error.is_none() {
                    state.error = Some(error);
                }
                self.healthy.store(false, Ordering::Release);
            }
            Ok(paths) if state.error.is_none() => {
                state.pending.extend(paths);
                if state.pending.len() > CAPACITY {
                    state.pending.clear();
                    state.error = Some("notification path limit exceeded");
                    self.healthy.store(false, Ordering::Release);
                }
            }
            Ok(_) => {}
        }
        // Release the journal before waking its sole consumer. The worker
        // can reconcile and renew a displayed page immediately, rather than
        // wait out an idle polling interval with its permits invalidated.
        drop(state);
        self.wake_worker();
    }

    pub(super) fn retire(&self) {
        self.record(Err("notification watcher retired"));
    }

    pub(super) fn drain(&self) -> Result<(IndexLease, BTreeSet<PathBuf>), &'static str> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => {
                self.healthy.store(false, Ordering::Release);
                self.epoch.fetch_add(1, Ordering::AcqRel);
                return Err("notification state lock failed");
            }
        };
        if let Some(error) = state.error {
            return Err(error);
        }
        let paths = std::mem::take(&mut state.pending);
        let lease = self.lease();
        Ok((lease, paths))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_more_than_128_events_and_duplicate_paths() {
        let notices = Notices::default();
        let initial = notices.lease();
        for _ in 0..512 {
            notices.record(Ok(vec![PathBuf::from("same")]));
        }
        assert!(!initial.current());
        let (lease, paths) = notices.drain().unwrap();
        assert_eq!(paths, [PathBuf::from("same")].into_iter().collect());
        assert!(lease.current());
        assert!(notices.drain().unwrap().1.is_empty());
    }

    #[test]
    fn distinct_path_limit_fails_closed_and_error_is_sticky() {
        let notices = Notices::default();
        for index in 0..=CAPACITY {
            notices.record(Ok(vec![PathBuf::from(format!("path-{index}"))]));
        }
        assert_eq!(
            notices.drain().err(),
            Some("notification path limit exceeded")
        );
        assert!(!notices.lease().current());
        notices.record(Ok(vec![PathBuf::from("later")]));
        assert_eq!(
            notices.drain().err(),
            Some("notification path limit exceeded")
        );
    }

    #[test]
    fn errors_and_retirement_invalidate_outstanding_leases() {
        let notices = Notices::default();
        let lease = notices.lease();
        notices.record(Err("uncertain event"));
        assert!(!lease.current());
        assert_eq!(notices.drain().err(), Some("uncertain event"));
        let retired = notices.lease();
        assert!(!retired.current());
        notices.retire();
        assert_eq!(notices.drain().err(), Some("uncertain event"));
    }

    #[test]
    fn a_change_after_drain_remains_pending() {
        let notices = Notices::default();
        notices.record(Ok(vec![PathBuf::from("before")]));
        let (_, before) = notices.drain().unwrap();
        notices.record(Ok(vec![PathBuf::from("racing")]));
        let (_, after) = notices.drain().unwrap();
        assert_eq!(before, [PathBuf::from("before")].into_iter().collect());
        assert_eq!(after, [PathBuf::from("racing")].into_iter().collect());
    }
}
