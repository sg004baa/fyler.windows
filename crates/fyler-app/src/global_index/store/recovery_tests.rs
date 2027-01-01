use super::*;

fn scope() -> Result<(tempfile::TempDir, Scope)> {
    let root = tempfile::tempdir()?;
    let path = root.path().to_owned();
    let id =
        fyler_fsops::catalog::current_root_identity(&path).context("Missing generated root")?;
    Ok((root, Scope { path, id }))
}

fn leaf(root: &Scope, relative: impl Into<String>, file: u128) -> Leaf {
    Leaf {
        relative: relative.into(),
        kind: EntryKind::File,
        id: FileIdentity {
            volume: root.id.volume,
            file,
        },
        meta: EntryMeta::default(),
    }
}

fn all_leaves(store: &Store, stamp: &Stamp) -> Result<Vec<Leaf>> {
    let mut leaves = Vec::new();
    let mut after = String::new();
    loop {
        let page = store.page(stamp, &after, None)?;
        let Some(last) = page.last() else { break };
        after.clone_from(&last.relative);
        leaves.extend(page);
    }
    Ok(leaves)
}

#[test]
fn replacement_keeps_old_snapshot_and_preserves_path_and_identity_order() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    store.append(
        &build,
        &[
            leaf(&root, "a-", 10),
            Leaf {
                kind: EntryKind::Dir,
                ..leaf(&root, "a", 11)
            },
            leaf(&root, "a/child", 12),
            leaf(&root, "same.txt", 13),
            leaf(&root, "tree/removed", 14),
            leaf(&root, "unchanged", 15),
        ],
    )?;
    let stamp = store.seal(build)?;
    let before = store.candidates(&stamp)?;
    let before_paths = (0..before.len())
        .map(|index| before.relative(index))
        .collect::<Vec<_>>();

    store.replace_subtrees(
        Update::Published(&stamp),
        ["same.txt", "tree"],
        |path, emit| {
            if path == "same.txt" {
                emit(leaf(&root, "same.txt", 99))?;
            } else {
                emit(leaf(&root, "tree/added", 16))?;
            }
            Ok(())
        },
    )?;

    let after = store.candidates(&stamp)?;
    assert_ne!(
        before_paths,
        (0..after.len())
            .map(|i| after.relative(i))
            .collect::<Vec<_>>()
    );
    assert_eq!(before.len(), 6);
    assert_eq!(before.relative(0), "a");
    assert_eq!(before.relative(1), "a-");
    assert_eq!(before.relative(2), "a/child");
    assert_eq!(before.relative(3), "same.txt");
    assert!(before_paths.iter().any(|path| path == "tree/removed"));
    assert!(
        (0..before.len())
            .map(|i| before.relative(i))
            .collect::<Vec<_>>()
            == before_paths
    );

    let current = store.page(&stamp, "", None)?;
    assert_eq!(
        current
            .iter()
            .map(|row| row.relative.as_str())
            .collect::<Vec<_>>(),
        ["a", "a-", "a/child", "same.txt", "tree/added", "unchanged",]
    );
    assert_eq!(
        current
            .iter()
            .find(|row| row.relative == "same.txt")
            .unwrap()
            .id
            .file,
        99
    );
    assert_eq!(
        current
            .iter()
            .find(|row| row.relative == "unchanged")
            .unwrap()
            .id
            .file,
        15
    );
    Ok(())
}

#[test]
fn checkpointed_delta_merges_and_reopens_with_enough_changed_rows() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let leaves = (0..600)
        .map(|index| {
            if index < 300 {
                leaf(&root, format!("tree/old-{index:03}"), index + 1)
            } else {
                leaf(&root, format!("kept-{index:03}"), index + 1)
            }
        })
        .collect::<Vec<_>>();
    for batch in leaves.chunks(CHUNK) {
        store.append(&build, batch)?;
    }
    let stamp = store.seal(build)?;
    store.replace_subtrees(Update::Published(&stamp), ["tree"], |_, emit| {
        for index in 0..260 {
            emit(leaf(&root, format!("tree/new-{index:03}"), 10_000 + index))?;
        }
        Ok(())
    })?;
    store.checkpoint(&stamp, b"policy-v1", 0x0102_0304_0506_0708, 77, 19)?;
    drop(store);

    let mut reopened = Store::open(cache.path())?;
    let (stamp, journal, next, inaccessible) = reopened
        .resume(&root, b"policy-v1")?
        .context("Expected checkpointed generation")?;
    assert_eq!(
        (journal, next, inaccessible),
        (0x0102_0304_0506_0708, 77, 19)
    );
    let page = all_leaves(&reopened, &stamp)?;
    assert_eq!(page[0].relative, "kept-300");
    assert_eq!(
        page.iter()
            .filter(|row| row.relative.starts_with("tree/new-"))
            .count(),
        260
    );
    assert!(
        page.iter()
            .all(|row| !row.relative.starts_with("tree/old-"))
    );
    assert_eq!(
        page.iter()
            .find(|row| row.relative == "tree/new-259")
            .unwrap()
            .id
            .file,
        10_259
    );

    assert!(reopened.merge_one(&[&stamp])?);
    drop(reopened);

    let final_store = Store::open(cache.path())?;
    let (stamp, journal, next, inaccessible) = final_store
        .resume(&root, b"policy-v1")?
        .context("Expected merged checkpointed generation")?;
    assert_eq!(
        (journal, next, inaccessible),
        (0x0102_0304_0506_0708, 77, 19)
    );
    let page = all_leaves(&final_store, &stamp)?;
    assert_eq!(page.len(), 560);
    assert_eq!(
        page.iter()
            .filter(|row| row.relative.starts_with("tree/new-"))
            .count(),
        260
    );
    assert!(
        page.iter()
            .all(|row| !row.relative.starts_with("tree/old-"))
    );
    Ok(())
}

#[test]
fn missing_packed_blob_rejects_resume_without_losing_policy_and_allows_rebuild() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let registered = fyler_fsops::index_io::IndexRoot {
        path: PathBuf::from(r"R:\generated-registration"),
        identity: root.id.clone(),
        volume: None,
    };
    let rule = super::super::exclusion::Rule {
        path: root.path.join("private"),
        scope: fyler_fsops::index_io::IndexRoot {
            path: root.path.clone(),
            ..registered.clone()
        },
    };
    let mut store = Store::open(cache.path())?;
    store.register(&registered)?;
    store.exclude(&rule)?;
    let build = store.start(root.clone())?;
    store.append(&build, &[leaf(&root, "saved.txt", 41)])?;
    let stamp = store.seal(build)?;
    store.checkpoint(&stamp, b"policy-v1", 3, 4, 5)?;
    let blob: String = store.db.query_row(
        "SELECT blob FROM scope WHERE generation=?",
        [stamp.generation],
        |row| row.get(0),
    )?;
    let blob_path = store.blob_path(&blob)?;
    drop(store);
    std::fs::remove_file(blob_path)?;

    let mut reopened = Store::open(cache.path())?;
    assert!(reopened.resume(&root, b"policy-v1").is_err());
    assert_eq!(reopened.registrations()?, [registered]);
    assert_eq!(reopened.exclusions()?, [rule]);

    let rebuilt = reopened.start(root.clone())?;
    reopened.append(&rebuilt, &[leaf(&root, "rebuilt.txt", 42)])?;
    let rebuilt = reopened.seal(rebuilt)?;
    assert_eq!(
        reopened.page(&rebuilt, "", None)?[0].relative,
        "rebuilt.txt"
    );
    Ok(())
}
