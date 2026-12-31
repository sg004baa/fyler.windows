use super::*;
use index_io::journal;

/// Attempt to publish a sealed generation and catch it up to the current
/// journal position. Any uncertainty leaves the scope for the normal builder.
pub(super) fn resume(
    store: &mut Store,
    live: &mut Live,
    permit: impl Fn() -> bool,
) -> Result<bool> {
    let policy = policy_key(&live.root, &live.excluded);
    let Some((stamp, journal, next, inaccessible)) = store.resume(
        &Scope {
            path: live.root.path.clone(),
            id: live.root.identity.clone(),
        },
        &policy,
    )?
    else {
        return Ok(false);
    };
    ensure!(
        live.root.current() && permit(),
        "Index scope retired during resume"
    );
    let outcome = (|| -> Result<()> {
        let watcher = IndexWatch::start(&live.root, live.excluded.clone())?;
        let from = journal::Cursor { id: journal, next };
        // Start watching before this checkpoint so the native watcher closes the
        // gap between the persisted cursor and the active session.
        let until = journal::checkpoint(&live.root)?;
        let changes = journal::changes(&live.root, from, until, &permit)?;
        let root_frn = u64::try_from(live.root.identity.file)?;
        let mut paths = BTreeSet::new();
        for (parent, changed) in changes {
            ensure!(permit(), "Index resume interrupted");
            let relative = if parent == root_frn {
                String::new()
            } else if let Some(path) = store.directory(&stamp, parent)? {
                path
            } else {
                // A new directory is scanned when processing its parent.
                continue;
            };
            let folder = live.root.path.join(&relative);
            if live.excluded.is_pruned(&live.root, &folder) {
                continue;
            }
            if !relative.is_empty() && !live.excluded.allows_scope(&live.root, &folder) {
                paths.insert(folder);
                continue;
            }
            // Unprivileged USN records omit names. Resolve both sides of a
            // rename using the saved directory and its current direct children.
            for (path, id) in store.children(&stamp, &relative)? {
                if changed.contains(&u64::try_from(id)?) {
                    paths.insert(live.root.path.join(path));
                }
            }
            index_io::walk_scoped(
                &live.root,
                &folder,
                false,
                &live.excluded,
                &permit,
                |entry| {
                    if entry.relative != relative
                        && changed.contains(&u64::try_from(entry.identity.file)?)
                    {
                        paths.insert(live.root.path.join(entry.relative));
                    }
                    Ok(())
                },
            )?;
        }
        live.ready = Some((stamp, watcher.lease()));
        live.watcher = Some(watcher);
        live.complete = true;
        live.inaccessible = inaccessible;
        apply_paths(store, live, None, paths, &permit)?;
        // Drain notifications queued between checkpoint and the catch-up walk.
        let lease = apply_changes(store, live, None, &permit)?;
        ensure!(
            permit() && live.identity_current() && lease.healthy(),
            "Index scope retired during resume"
        );
        live.ready.as_mut().expect("resumed generation").1 = lease;
        live.rebuild_due = false;
        store.checkpoint(
            &live.ready.as_ref().expect("resumed generation").0,
            &policy,
            until.id,
            until.next,
            live.inaccessible,
        )?;
        Ok(())
    })();
    if let Err(error) = outcome {
        live.ready = None;
        live.complete = false;
        live.watcher = None;
        live.inaccessible = 0;
        return Err(error);
    }
    Ok(true)
}

pub(super) fn save_build_checkpoint(
    store: &mut Store,
    live: &Live,
    cursor: journal::Cursor,
) -> Result<()> {
    let (stamp, _) = live
        .ready
        .as_ref()
        .context("Sealed generation unavailable")?;
    store.checkpoint(
        stamp,
        &policy_key(&live.root, &live.excluded),
        cursor.id,
        cursor.next,
        live.inaccessible,
    )
}

fn policy_key(root: &IndexRoot, excluded: &Exclusions) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;

    let mut key = excluded.cache_key();
    match &root.volume {
        Some(volume) => {
            key.push(1);
            for unit in volume.as_os_str().encode_wide() {
                key.extend_from_slice(&unit.to_le_bytes());
            }
        }
        None => key.push(0),
    }
    key
}

#[cfg(test)]
#[test]
#[ignore = "requires an explicitly enabled native NTFS USN journal test"]
fn restart_catches_up_closed_session_changes() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = IndexRoot {
        path: files.path().to_owned(),
        identity: fyler_fsops::catalog::current_root_identity(files.path())
            .context("test root identity unavailable")?,
        volume: None,
    };
    let original = root.path.join("rename-before.txt");
    std::fs::write(&original, b"before")?;
    std::fs::create_dir(root.path.join("nested"))?;
    std::fs::write(root.path.join("deleted.txt"), b"deleted")?;
    let policy = Policy::default();
    let excluded = Exclusions::default();
    let mut first_store = Store::open(cache.path())?;
    let mut first = Live::new(root.clone(), policy.lease());
    first.excluded = excluded.clone();
    first.watcher = Some(IndexWatch::start(&root, excluded.clone())?);
    let cursor = journal::checkpoint(&root)?;
    build(
        &mut first_store,
        &mut first,
        &excluded,
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    save_build_checkpoint(&mut first_store, &first, cursor)?;
    let generation = first.ready.as_ref().expect("sealed build").0.generation();
    drop(first);
    drop(first_store);

    let renamed = root.path.join("renamed.txt");
    std::fs::rename(&original, &renamed)?;
    std::fs::write(root.path.join("created.txt"), b"created")?;
    std::fs::remove_file(root.path.join("deleted.txt"))?;
    std::fs::create_dir(root.path.join("nested/new"))?;
    std::fs::write(root.path.join("nested/new/child.txt"), b"child")?;

    let mut second_store = Store::open(cache.path())?;
    let mut second = Live::new(root, policy.lease());
    second.excluded = excluded;
    ensure!(
        resume(&mut second_store, &mut second, || true)?,
        "sealed generation was not reused"
    );
    let stamp = &second.ready.as_ref().expect("resumed generation").0;
    ensure!(
        stamp.generation() == generation,
        "restart replaced the sealed generation"
    );
    ensure!(
        second_store.leaf(stamp, "rename-before.txt")?.is_none(),
        "old rename path remains"
    );
    ensure!(
        second_store.leaf(stamp, "renamed.txt")?.is_some(),
        "renamed file is missing"
    );
    ensure!(
        second_store.leaf(stamp, "created.txt")?.is_some(),
        "new file is missing"
    );
    ensure!(
        second_store.leaf(stamp, "deleted.txt")?.is_none(),
        "deleted file remains"
    );
    assert!(second_store.leaf(stamp, "nested/new/child.txt")?.is_some());
    let key = policy_key(&second.root, &second.excluded);
    second_store.checkpoint(stamp, &key, cursor.id ^ 1, cursor.next, 0)?;
    let mut invalid = Live::new(second.root.clone(), policy.lease());
    drop(second);
    assert!(resume(&mut second_store, &mut invalid, || true).is_err());
    assert!(invalid.ready.is_none() && invalid.needs_build(Instant::now()));
    Ok(())
}
