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
type Notification = (u64, Result<Arc<[PathBuf]>, &'static str>);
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
    pub(super) fn record(&self, paths: Result<Vec<PathBuf>, &'static str>) {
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

    pub(super) fn since(
        &self,
        old: &IndexLease,
    ) -> Result<(IndexLease, BTreeSet<PathBuf>), &'static str> {
        if !Arc::ptr_eq(&self.epoch, &old.source) {
            return Err("notification ticket belongs to another watcher");
        }
        let (current, bounded) = {
            // Drop the lock before allocating path strings or sorting.
            let entries = self
                .entries
                .lock()
                .map_err(|_| "notification journal lock failed")?;
            let current = self.lease();
            let mut copied = Vec::new();
            if current.expected != old.expected {
                let mut next = old
                    .expected
                    .checked_add(1)
                    .ok_or("notification sequence overflow")?;
                for (serial, payload) in entries.iter().filter(|(seq, _)| *seq > old.expected) {
                    if *serial != next {
                        return Err("notification history gap or 128-event limit exceeded");
                    }
                    copied.push(payload.as_ref().map_err(|reason| *reason)?.clone());
                    next = next
                        .checked_add(1)
                        .ok_or("notification sequence overflow")?;
                }
                if next
                    != current
                        .expected
                        .checked_add(1)
                        .ok_or("notification sequence overflow")?
                {
                    return Err("notification history gap or 128-event limit exceeded");
                }
            }
            (current, copied)
        };
        let mut paths = BTreeSet::new();
        for batch in bounded {
            paths.extend(batch.iter().cloned());
            if paths.len() > CAPACITY {
                return Err("128 distinct notified paths exceeded");
            }
        }
        if !current.current() {
            return Err("notifications changed during validation");
        }
        Ok((current, paths))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn permits_only_ordered_bounded_current_notifications() {
        let journal = Notices::default();
        let one = journal.lease();
        journal.record(Ok(vec![PathBuf::from("b")]));
        journal.record(Ok(vec![PathBuf::from("a"), PathBuf::from("b")]));
        assert!(!one.current());
        let (two, paths) = journal.since(&one).unwrap();
        assert_eq!(
            paths,
            [PathBuf::from("a"), PathBuf::from("b")]
                .into_iter()
                .collect()
        );
        assert!(two.current());
        journal.record(Err("test uncertain event"));
        assert_eq!(journal.since(&two).err(), Some("test uncertain event"));
        let starts = journal.lease();
        for _ in 0..=CAPACITY {
            journal.record(Ok(vec![PathBuf::from("same")]));
        }
        assert_eq!(
            journal.since(&starts).err(),
            Some("notification history gap or 128-event limit exceeded")
        );
        assert_eq!(
            Notices::default().since(&journal.lease()).err(),
            Some("notification ticket belongs to another watcher")
        );
    }

    #[test]
    fn lost_callback_generation_cannot_be_skipped() {
        let journal = Notices::default();
        let earlier = journal.lease();
        // A callback failure may invalidate the lease without delivering
        // a payload; the following known event must not bridge that gap.
        journal.epoch.fetch_add(1, Ordering::AcqRel);
        journal.record(Ok(vec![PathBuf::from("last")]));
        assert!(!earlier.current());
        assert_eq!(
            journal.since(&earlier).err(),
            Some("notification history gap or 128-event limit exceeded")
        );
    }
}
