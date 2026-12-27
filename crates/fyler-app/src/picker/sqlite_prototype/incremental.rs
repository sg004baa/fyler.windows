//! Updates only the opt-in generated prototype, never an actual user catalog.
use super::*;

const MAX_CHANGES: usize = 64;

pub(super) struct ChangeBatch {
    root: FixtureRoot,
    previous: u64,
}
impl ChangeBatch {
    pub(super) fn begin(root: &FixtureRoot) -> Self {
        root.mutations_inflight.fetch_add(1, Ordering::AcqRel);
        Self {
            root: root.clone(),
            previous: root.changed(),
        }
    }
}
impl Drop for ChangeBatch {
    fn drop(&mut self) {
        self.root.mutations_inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) enum Change {
    Add(String, FileIdentity),
    Remove(String, FileIdentity),
    Move(String, String, FileIdentity),
}

impl Fixture {
    pub(super) fn apply_changes(
        &self,
        batch: ChangeBatch,
        changes: &[Change],
        cancel: &AtomicBool,
        before_seal: impl FnOnce() -> Result<()>,
    ) -> Result<usize> {
        let root = &batch.root;
        let observed = batch
            .previous
            .checked_add(1)
            .context("Change epoch overflow")?;
        let verify_batch = || -> Result<()> {
            ensure!(
                self.owns(root)
                    && root.mutations_inflight.load(Ordering::Acquire) == 1
                    && root.epoch.load(Ordering::Acquire) == observed
                    && !cancel.load(Ordering::Acquire)
                    && root.readable(),
                "Generated source changed, became unavailable, or was superseded"
            );
            Ok(())
        };
        verify_batch()?;
        ensure!(
            (1..=MAX_CHANGES).contains(&changes.len()),
            "Missing or overflowed notifications"
        );
        let mut adds = Vec::new();
        let mut removes = Vec::new();
        for change in changes {
            match change {
                Change::Add(at, id) => adds.push((at, id)),
                Change::Remove(at, id) => removes.push((at, id)),
                Change::Move(from, to, id) => {
                    removes.push((from, id));
                    adds.push((to, id));
                }
            }
        }
        let mut distinct = BTreeSet::new();
        for (path, _) in adds.iter().chain(&removes) {
            // A directory reshape or overlapping leaf changes need a rebuild.
            ensure!(
                safe_relative(path) && path.split('/').count() <= 2 && distinct.insert(path),
                "Uncertain generated leaf paths"
            );
        }

        let mut db = self.writable()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        ensure!(version == VERSION, "Unknown experiment schema");
        let (id, epoch, complete, count): (Vec<u8>, i64, bool, i64) = tx
            .query_row(
                "SELECT identity,epoch,complete,nrows FROM roots WHERE slot=?",
                [root.slot],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .context("Generated source has no complete base")?;
        ensure!(
            id == identity_bytes(&root.identity)
                && complete
                && u64::try_from(epoch)? == batch.previous,
            "Generated stream is not contiguous with the sealed index"
        );
        let count = usize::try_from(count)?
            .checked_sub(removes.len())
            .and_then(|n| n.checked_add(adds.len()))
            .filter(|n| *n <= MAX_FILES + 2)
            .context("Generated row budget or count did not match")?;
        let mut hidden = Vec::new();
        for (path, id) in &removes {
            check_removed(&tx, root, path)?;
            ensure!(
                tx.execute(
                    "DELETE FROM entries WHERE slot=? AND rel=? AND kind=2 AND identity=?",
                    params![root.slot, path, identity_bytes(id)]
                )? == 1,
                "The old generated row did not match the notification"
            );
        }
        for (path, id) in &adds {
            let mask = check_added(&tx, root, path, id)?;
            tx.execute(
                "INSERT INTO entries VALUES(?,?,2,?,?)",
                params![root.slot, path, i64::from(mask), identity_bytes(id)],
            )?;
            hidden.push(mask);
        }
        before_seal()?;
        verify_batch()?;
        for (path, _) in removes {
            check_removed(&tx, root, path)?;
        }
        for ((path, id), mask) in adds.into_iter().zip(hidden) {
            ensure!(
                check_added(&tx, root, path, id)? == mask,
                "Generated leaf changed while sealing"
            );
        }
        verify_batch()?;
        tx.execute(
            "UPDATE roots SET epoch=?,nrows=? WHERE slot=?",
            params![i64::try_from(observed)?, i64::try_from(count)?, root.slot],
        )?;
        tx.commit()?;
        Ok(count)
    }
}
fn check_parent(tx: &rusqlite::Transaction<'_>, root: &FixtureRoot, leaf: &str) -> Result<bool> {
    let Some((parent, _)) = leaf.rsplit_once('/') else {
        ensure!(root.readable(), "Generated root unavailable");
        return Ok(false);
    };
    let (id, hidden): (Vec<u8>, bool) = tx
        .query_row(
            "SELECT identity,hidden FROM entries WHERE slot=? AND rel=? AND kind=1",
            params![root.slot, parent],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .context("Generated parent not indexed")?;
    let (live, attrs) =
        fyler_fsops::catalog::current_candidate(&root.path, parent, EntryKind::Dir, true)
            .context("Generated parent unavailable")?;
    ensure!(
        id == identity_bytes(&live)
            && attrs.hidden == hidden
            && fyler_fsops::catalog::current_root_identity(&root.path.join(parent)).as_ref()
                == Some(&live),
        "Generated parent no longer matches coverage"
    );
    Ok(hidden)
}
fn check_removed(tx: &rusqlite::Transaction<'_>, root: &FixtureRoot, path: &str) -> Result<()> {
    check_parent(tx, root, path)?;
    ensure!(
        std::fs::symlink_metadata(root.path.join(path))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "Generated deletion is uncertain"
    );
    Ok(())
}
fn check_added(
    tx: &rusqlite::Transaction<'_>,
    root: &FixtureRoot,
    path: &str,
    id: &FileIdentity,
) -> Result<bool> {
    let hidden = check_parent(tx, root, path)?;
    let (live, attrs) =
        fyler_fsops::catalog::current_candidate(&root.path, path, EntryKind::File, true)
            .context("Generated new leaf unavailable")?;
    ensure!(
        &live == id && !attrs.is_placeholder,
        "Generated new leaf does not match"
    );
    Ok(hidden || attrs.hidden)
}

fn file_id(root: &FixtureRoot, path: &str) -> Result<FileIdentity> {
    fyler_fsops::catalog::current_candidate_identity(&root.path, path, EntryKind::File, true)
        .context("Generated file unavailable")
}
fn create(root: &FixtureRoot, path: &str) -> Result<Change> {
    std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(root.path.join(path))?;
    Ok(Change::Add(path.into(), file_id(root, path)?))
}
pub(super) fn run_sample(f: &Fixture, files: usize) -> Result<Duration> {
    let root = f.root(0)?;
    let batch = ChangeBatch::begin(root);
    let old = "sub/資料-000000.txt";
    let id = file_id(root, old)?;
    std::fs::remove_file(root.path.join(old))?;
    let mut changes = vec![
        Change::Remove(old.into(), id),
        create(root, "sub/増分.txt")?,
    ];
    if files > 1 {
        let from = "sub-copy/資料-000001.txt";
        let to = "sub/移動.txt";
        let id = file_id(root, from)?;
        std::fs::rename(root.path.join(from), root.path.join(to))?;
        changes.push(Change::Move(from.into(), to.into(), id));
    }
    let at = Instant::now();
    let cancel = AtomicBool::new(false);
    let count = f.apply_changes(batch, &changes, &cancel, || Ok(()))?;
    let elapsed = at.elapsed();
    let newest = f.read_subtree(root, "sub", &cancel)?;
    let result = search(newest, "exact:増分.txt", false)?;
    ensure!(
        result_paths(&result) == ["増分.txt"],
        "Generated addition not found"
    );
    println!(
        "Generated change batch: {} operations, {count} rows, {elapsed:?} excluding hydrate/query",
        changes.len()
    );
    Ok(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sealed(f: &Fixture, root: &FixtureRoot, cancel: &AtomicBool) -> Result<usize> {
        f.rebuild(root, cancel, || Ok(()))
    }
    fn current(f: &Fixture, root: &FixtureRoot) -> Result<i64> {
        Ok(f.reader()?
            .query_row("SELECT epoch FROM roots WHERE slot=?", [root.slot], |r| {
                r.get(0)
            })?)
    }
    #[test]
    fn generated_create_delete_rename_expire_old_names_counts_and_selection() -> Result<()> {
        let f = Fixture::new()?;
        f.seed(12)?;
        let root = f.root(0)?;
        let stop = AtomicBool::new(false);
        assert_eq!(sealed(&f, root, &stop)?, 14);
        let held = f.read_subtree(root, "sub", &stop)?;
        let needle = "exact:資料-000000.txt";
        let GuiEvent::PickerResults {
            results,
            indexed_count: 1,
            ..
        } = search(held.clone(), needle, false)?
        else {
            bail!("Expected a generated hit")
        };
        let hit = &results[0].target;
        let before = current(&f, root)?;
        run_sample(&f, 12)?;
        assert_eq!(current(&f, root)?, before + 1);
        assert!(matches!(search(held.clone(),needle,false)?,
            GuiEvent::PickerResults { results,indexed_count:0,fresh_until:None,indexing:true,.. }
                if results.is_empty()));
        assert!(
            held.check_selection(&hit.root, "資料-000000.txt", EntryKind::File, false, needle)
                .is_none()
        );
        let scope = f.read_subtree(root, "", &stop)?;
        for gone in [needle, "exact:資料-000001.txt"] {
            assert!(result_paths(&search(scope.clone(), gone, false)?).is_empty());
        }
        assert_eq!(
            result_paths(&search(scope, "exact:移動.txt", false)?),
            ["sub/移動.txt"]
        );
        Ok(())
    }
    #[test]
    fn generated_gap_overflow_and_in_flight_changes_need_a_new_scan() -> Result<()> {
        let f = Fixture::new()?;
        f.seed(12)?;
        let root = f.root(0)?;
        let stop = AtomicBool::new(false);
        sealed(&f, root, &stop)?;
        let before = current(&f, root)?;
        let one = ChangeBatch::begin(root);
        assert!(sealed(&f, root, &stop).is_err());
        let a = create(root, "sub/one.txt")?;
        let two = ChangeBatch::begin(root);
        let b = create(root, "sub/two.txt")?;
        assert!(f.apply_changes(two, &[b], &stop, || Ok(())).is_err());
        assert!(f.apply_changes(one, &[a], &stop, || Ok(())).is_err());
        assert_eq!(current(&f, root)?, before);
        assert!(f.read_subtree(root, "sub", &stop).is_err());
        let immediate = memory_subtree(&root.path.join("sub"))?;
        assert_eq!(
            result_paths(&search(immediate, "exact:two.txt", false)?),
            ["two.txt"]
        );
        assert_eq!(sealed(&f, root, &stop)?, 16);
        let over = ChangeBatch::begin(root);
        let changes = (0..=MAX_CHANGES)
            .map(|n| create(root, &format!("sub/pending-{n}.txt")))
            .collect::<Result<Vec<_>>>()?;
        assert!(f.apply_changes(over, &changes, &stop, || Ok(())).is_err());
        let later = ChangeBatch::begin(root);
        let c = create(root, "sub/after-gap.txt")?;
        assert!(f.apply_changes(later, &[c], &stop, || Ok(())).is_err());
        assert!(f.read_subtree(root, "sub", &stop).is_err());
        assert_eq!(sealed(&f, root, &stop)?, 16 + MAX_CHANGES + 2);
        assert_eq!(
            result_paths(&search(
                f.read_subtree(root, "sub", &stop)?,
                "exact:after-gap.txt",
                false
            )?),
            ["after-gap.txt"]
        );
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn generated_parent_revoked_before_seal_requires_a_complete_rebuild() -> Result<()> {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;

        let f = Fixture::new()?;
        f.seed(12)?;
        let root = f.root(0)?;
        let stop = AtomicBool::new(false);
        sealed(&f, root, &stop)?;
        let before = current(&f, root)?;
        let parent = root.path.join("sub");
        struct Restore<'a>(&'a Path, Permissions);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                fs::set_permissions(self.0, self.1.clone())
                    .expect("restore generated parent permissions");
            }
        }
        let restore = Restore(&parent, fs::metadata(&parent)?.permissions());
        fs::set_permissions(&parent, Permissions::from_mode(0o000))?;
        if fs::read_dir(&parent).is_ok() {
            eprintln!("Generated chmod test skipped: runner bypasses directory permissions");
            return Ok(());
        }
        drop(restore);

        let batch = ChangeBatch::begin(root);
        let change = create(root, "sub/prepared.txt")?;
        let restore = Restore(&parent, fs::metadata(&parent)?.permissions());
        assert!(
            f.apply_changes(batch, &[change], &stop, || {
                fs::set_permissions(&parent, Permissions::from_mode(0o000))?;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(current(&f, root)?, before);
        assert!(sealed(&f, root, &stop).is_err());
        assert!(f.read_subtree(root, "sub", &stop).is_err());
        drop(restore);
        assert!(f.read_subtree(root, "sub", &stop).is_err());
        assert_eq!(sealed(&f, root, &stop)?, 15);
        let search_scope = f.read_subtree(root, "sub", &stop)?;
        assert_eq!(
            result_paths(&search(search_scope, "exact:prepared.txt", false)?),
            ["prepared.txt"]
        );
        Ok(())
    }

    #[test]
    fn generated_interrupted_busy_and_replaced_sources_do_not_publish() -> Result<()> {
        let f = Fixture::new()?;
        f.seed(12)?;
        let root = f.root(0)?;
        let stop = AtomicBool::new(false);
        sealed(&f, root, &stop)?;
        let before = current(&f, root)?;
        let batch = ChangeBatch::begin(root);
        let change = create(root, "sub/cancel.txt")?;
        assert!(
            f.apply_changes(batch, &[change], &stop, || {
                assert_eq!(current(&f, root)?, before);
                assert!(f.read_subtree(root, "", &stop).is_err());
                stop.store(true, Ordering::Release);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(current(&f, root)?, before);
        stop.store(false, Ordering::Release);
        assert!(
            f.rebuild(root, &stop, || bail!("Generated scan interrupted at seal"))
                .is_err()
        );
        assert_eq!(current(&f, root)?, before);
        assert!(f.read_subtree(root, "", &stop).is_err());
        assert_eq!(sealed(&f, root, &stop)?, 15);

        let lock = f.writable()?;
        lock.execute_batch("BEGIN EXCLUSIVE")?;
        let busy = ChangeBatch::begin(root);
        let change = create(root, "sub/busy.txt")?;
        assert!(f.apply_changes(busy, &[change], &stop, || Ok(())).is_err());
        drop(lock);
        assert!(f.read_subtree(root, "", &stop).is_err());
        assert_eq!(sealed(&f, root, &stop)?, 16);

        let replace = ChangeBatch::begin(root);
        let change = create(root, "sub/replaced.txt")?;
        let parked = f._state.path().join("parked-generated");
        assert!(
            f.apply_changes(replace, &[change], &stop, || {
                std::fs::rename(&root.path, &parked)?;
                std::fs::create_dir(&root.path)?;
                Ok(())
            })
            .is_err()
        );
        assert!(f.read_subtree(root, "", &stop).is_err());
        assert!(sealed(&f, root, &stop).is_err());
        std::fs::remove_dir(&root.path)?;
        std::fs::rename(&parked, &root.path)?;
        assert!(f.read_subtree(root, "", &stop).is_err());
        assert_eq!(sealed(&f, root, &stop)?, 17);
        Ok(())
    }
}
