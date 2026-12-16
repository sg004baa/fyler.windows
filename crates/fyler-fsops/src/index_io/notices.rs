//! A bounded, in-session notification bridge. It is not a durable event
//! journal: gaps, foreign tickets and every uncertain event fail closed.
use std::{
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

const CAPACITY: usize = 128;
type Notification = (u64, Option<Arc<[PathBuf]>>);
#[derive(Clone)]
pub struct IndexLease {
    source: Arc<AtomicU64>,
    expected: u64,
}
impl IndexLease {
    pub fn current(&self) -> bool {
        self.source.load(Ordering::Acquire) == self.expected
    }
}

#[derive(Default)]
pub(super) struct Notices {
    epoch: Arc<AtomicU64>,
    entries: Mutex<VecDeque<Notification>>,
}
impl Notices {
    pub(super) fn lease(&self) -> IndexLease {
        IndexLease {
            source: self.epoch.clone(),
            expected: self.epoch.load(Ordering::Acquire),
        }
    }

    /// Retire the old ticket before making changes available to the worker.
    /// The callback serializes only the bounded queue mutation, never I/O.
    pub(super) fn record(&self, paths: Option<Vec<PathBuf>>) {
        let paths = paths.map(Arc::from);
        let entries = self.entries.lock();
        let serial = self.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        if let Ok(mut queue) = entries {
            if queue.len() == CAPACITY {
                queue.pop_front();
            }
            queue.push_back((serial, paths));
        }
    }

    pub(super) fn since(&self, old: &IndexLease) -> Option<(IndexLease, BTreeSet<PathBuf>)> {
        if !Arc::ptr_eq(&self.epoch, &old.source) {
            return None;
        }
        let (current, bounded) = {
            // Drop the lock before allocating path strings or sorting.
            let entries = self.entries.lock().ok()?;
            let current = self.lease();
            let mut copied = Vec::new();
            if current.expected != old.expected {
                let mut next = old.expected.checked_add(1)?;
                for (serial, payload) in entries.iter().filter(|(seq, _)| *seq > old.expected) {
                    if *serial != next {
                        return None;
                    }
                    copied.push(payload.as_ref()?.clone());
                    next = next.checked_add(1)?;
                }
                if next != current.expected.checked_add(1)? {
                    return None;
                }
            }
            (current, copied)
        };
        let mut paths = BTreeSet::new();
        for batch in bounded {
            paths.extend(batch.iter().cloned());
            if paths.len() > CAPACITY {
                return None;
            }
        }
        if !current.current() {
            return None;
        }
        Some((current, paths))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permits_only_ordered_bounded_current_notifications() {
        let journal = Notices::default();
        let one = journal.lease();
        journal.record(Some(vec![PathBuf::from("b")]));
        journal.record(Some(vec![PathBuf::from("a"), PathBuf::from("b")]));
        assert!(!one.current());
        let (two, paths) = journal.since(&one).unwrap();
        assert_eq!(
            paths,
            [PathBuf::from("a"), PathBuf::from("b")]
                .into_iter()
                .collect()
        );
        assert!(two.current());
        journal.record(None);
        assert!(journal.since(&two).is_none());
        let starts = journal.lease();
        for _ in 0..=CAPACITY {
            journal.record(Some(vec![PathBuf::from("same")]));
        }
        assert!(journal.since(&starts).is_none());
        assert!(Notices::default().since(&journal.lease()).is_none());
    }

    #[test]
    fn lost_callback_generation_cannot_be_skipped() {
        let journal = Notices::default();
        let earlier = journal.lease();
        // A callback failure may invalidate the lease without delivering
        // a payload; the following known event must not bridge that gap.
        journal.epoch.fetch_add(1, Ordering::AcqRel);
        journal.record(Some(vec![PathBuf::from("last")]));
        assert!(!earlier.current());
        assert!(journal.since(&earlier).is_none());
    }
}
