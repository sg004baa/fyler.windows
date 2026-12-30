//! Synchronous delivery of this process's own filesystem mutations to active indexes.
use std::{
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, Weak},
};

use super::{Exclusions, IndexRoot, notices::Notices, record_notification_paths, within_path};

struct Subscriber {
    root: PathBuf,
    excluded: Exclusions,
    journal: Weak<Notices>,
}

static SUBSCRIBERS: LazyLock<Mutex<Vec<Subscriber>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Register an active watcher so local operations can invalidate its index.
/// Expired journals are removed whenever the registry is used.
pub(super) fn subscribe(root: &IndexRoot, excluded: &Exclusions, journal: &Arc<Notices>) {
    let mut subscribers = SUBSCRIBERS
        .lock()
        .expect("local index subscriber registry poisoned");
    subscribers.retain(|subscriber| subscriber.journal.strong_count() != 0);
    subscribers.push(Subscriber {
        root: root.path.clone(),
        excluded: excluded.clone(),
        journal: Arc::downgrade(journal),
    });
}

/// Report absolute paths touched by this process to every active matching
/// index. Journals coalesce paths and fail closed on overflow. The input is
/// consumed one path at a time so a large operation does not create an
/// unbounded intermediate queue.
pub fn record_local_changes(paths: impl IntoIterator<Item = PathBuf>) {
    let subscribers = {
        let mut registry = SUBSCRIBERS
            .lock()
            .expect("local index subscriber registry poisoned");
        registry.retain(|subscriber| subscriber.journal.strong_count() != 0);
        registry
            .iter()
            .filter_map(|subscriber| {
                subscriber.journal.upgrade().map(|journal| {
                    (
                        journal,
                        subscriber.root.clone(),
                        subscriber.excluded.clone(),
                    )
                })
            })
            .collect::<Vec<_>>()
    };
    if subscribers.is_empty() {
        return;
    }
    for path in paths {
        for (journal, root, excluded) in &subscribers {
            if within_path(&path, root) {
                record_notification_paths(journal, root, excluded, vec![path.clone()]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn watcher(root: &std::path::Path) -> Arc<Notices> {
        let root = IndexRoot {
            path: root.to_owned(),
            identity: crate::catalog::current_root_identity(root).unwrap(),
            volume: None,
        };
        let journal = Arc::new(Notices::waking_current_thread());
        subscribe(&root, &Exclusions::default(), &journal);
        journal
    }

    #[test]
    fn local_changes_reach_each_matching_subscriber_before_returning() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let first_journal = watcher(first.path());
        let second_journal = watcher(second.path());
        let first_path = first.path().join("nested/item");
        let second_path = second.path().join("other");
        record_local_changes([first_path.clone(), second_path.clone()]);

        let (_, first_pending) = first_journal.drain().unwrap();
        let (_, second_pending) = second_journal.drain().unwrap();
        assert_eq!(first_pending, [first_path].into_iter().collect());
        assert_eq!(second_pending, [second_path].into_iter().collect());

        let outside_path = outside.path().join("unrelated");
        record_local_changes([outside_path]);
        assert!(first_journal.drain().unwrap().1.is_empty());
        assert!(second_journal.drain().unwrap().1.is_empty());
    }

    #[test]
    fn local_changes_coalesce_and_exclusions_do_not_invalidate_other_scopes() {
        let temp = tempfile::tempdir().unwrap();
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let journal = Arc::new(Notices::default());
        let excluded = temp.path().join("cache");
        subscribe(
            &root,
            &Exclusions::new(vec![excluded.clone()], false),
            &journal,
        );
        let visible = temp.path().join("visible");
        record_local_changes([visible.clone(), visible.clone(), excluded.join("child")]);
        let (_, pending) = journal.drain().unwrap();
        assert_eq!(pending, [visible].into_iter().collect());
    }

    #[test]
    fn ambiguous_matching_change_invalidates_the_journal() {
        let temp = tempfile::tempdir().unwrap();
        let journal = watcher(temp.path());
        record_local_changes([temp.path().to_owned()]);
        assert_eq!(
            journal.drain().err().unwrap(),
            "notification path outside scope or ambiguous"
        );
    }

    #[test]
    fn overflow_invalidates_without_retaining_an_unbounded_path_set() {
        let temp = tempfile::tempdir().unwrap();
        let journal = watcher(temp.path());
        record_local_changes((0..16_385).map(|index| temp.path().join(format!("item-{index}"))));
        assert_eq!(
            journal.drain().err().unwrap(),
            "notification path limit exceeded"
        );
    }
}
