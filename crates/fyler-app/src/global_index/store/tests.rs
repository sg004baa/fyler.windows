use super::*;
fn scope() -> Result<(tempfile::TempDir, Scope)> {
    let root = tempfile::tempdir()?;
    let path = root.path().to_owned();
    let id =
        fyler_fsops::catalog::current_root_identity(&path).context("Missing generated root")?;
    Ok((root, Scope { path, id }))
}
#[test]
fn children_returns_only_direct_children_with_prefix_and_punctuation_siblings() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let paths = [
        "a",
        "a!mark",
        "a.txt",
        "a/deep/leaf",
        "a/inside",
        "a0",
        "folder",
        "folder!mark",
        "folder.txt",
        "folder/child",
        "folder/child/deep",
        "folder/child!mark",
        "folder/child.txt",
        "folder/z",
        "folder0",
        "z",
    ];
    let leaves = paths
        .iter()
        .enumerate()
        .map(|(index, relative)| Leaf {
            relative: (*relative).into(),
            kind: EntryKind::File,
            id: FileIdentity {
                volume: root.id.volume,
                file: index as u128 + 1,
            },
            meta: EntryMeta::default(),
        })
        .collect::<Vec<_>>();
    store.append(&build, &leaves)?;
    let stamp = store.seal(build)?;

    assert_eq!(
        store.children(&stamp, "")?,
        [
            "a",
            "a!mark",
            "a.txt",
            "a0",
            "folder",
            "folder!mark",
            "folder.txt",
            "folder0",
            "z",
        ]
        .into_iter()
        .map(|relative| {
            let index = paths.iter().position(|path| *path == relative).unwrap();
            (relative.to_owned(), index as u128 + 1)
        })
        .collect::<Vec<_>>()
    );
    assert_eq!(
        store.children(&stamp, "folder")?,
        [
            "folder/child",
            "folder/child!mark",
            "folder/child.txt",
            "folder/z",
        ]
        .into_iter()
        .map(|relative| {
            let index = paths.iter().position(|path| *path == relative).unwrap();
            (relative.to_owned(), index as u128 + 1)
        })
        .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn candidate_snapshots_are_stable_across_seal_and_reload() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let first = Leaf {
        relative: "a.txt".into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta: EntryMeta::default(),
    };
    store.append(&build, std::slice::from_ref(&first))?;
    let partial = store.building_stamp(&build);
    let before = store.candidates(&partial)?;
    assert_eq!(before.len(), 1);
    let second = Leaf {
        relative: "b.txt".into(),
        kind: EntryKind::Dir,
        ..first.clone()
    };
    store.append(&build, std::slice::from_ref(&second))?;
    let after = store.candidates(&partial)?;
    assert_eq!(before.len(), 1);
    assert_eq!(before.relative(0), "a.txt");
    assert_eq!(after.len(), 2);
    assert_eq!(after.relative(1), "b.txt");
    assert!(!Arc::ptr_eq(&before, &after));
    let sealed = store.seal(build)?;
    store.release_memory()?;
    assert!(store.candidates(&partial).is_err());
    let restored = store.candidates(&sealed)?;
    assert_eq!(restored.len(), 2);
    assert_eq!(restored.parts(1).2, EntryKind::Dir);
    Ok(())
}

#[test]
fn cold_candidate_snapshot_survives_cross_chunk_subtree_replacement() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let leaves = (0..600)
        .map(|index| Leaf {
            relative: if index < 300 {
                format!("folder/old-{index:03}")
            } else {
                format!("other-{index:03}")
            },
            kind: EntryKind::File,
            id: root.id.clone(),
            meta: EntryMeta::default(),
        })
        .collect::<Vec<_>>();
    for batch in leaves.chunks(CHUNK) {
        store.append(&build, batch)?;
    }
    let stamp = store.building_stamp(&build);
    store.release_memory()?;
    let before = store.candidates(&stamp)?;
    assert_eq!(before.len(), 600);

    store.replace_subtrees(Update::Building(&build), ["folder"], |_, emit| {
        for index in 0..300 {
            emit(Leaf {
                relative: format!("folder/new-{index:03}"),
                kind: EntryKind::Dir,
                id: root.id.clone(),
                meta: EntryMeta::default(),
            })?;
        }
        Ok(())
    })?;

    let after = store.candidates(&stamp)?;
    assert_eq!(before.len(), 600);
    assert!(before.relative(0).starts_with("folder/old-"));
    assert_eq!(after.len(), 600);
    let current = (0..after.len())
        .map(|index| (after.relative(index), after.parts(index).2))
        .collect::<Vec<_>>();
    assert!(
        current
            .iter()
            .any(|candidate| { candidate.0 == "folder/new-299" && candidate.1 == EntryKind::Dir })
    );
    assert!(
        !current
            .iter()
            .any(|candidate| candidate.0 == "folder/old-000")
    );
    assert!(current.iter().any(|candidate| candidate.0 == "other-599"));
    assert_eq!(
        current
            .iter()
            .filter(|candidate| candidate.0.starts_with("folder/new-"))
            .count(),
        300
    );
    assert!((0..before.len()).all(|index| {
        let relative = before.relative(index);
        relative.starts_with("folder/old-") || relative.starts_with("other-")
    }));
    Ok(())
}

#[test]
fn invalid_append_does_not_change_candidate_snapshot() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let valid = Leaf {
        relative: "valid.txt".into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta: EntryMeta::default(),
    };
    store.append(&build, std::slice::from_ref(&valid))?;
    let stamp = store.building_stamp(&build);
    let before = store.candidates(&stamp)?;
    let invalid = Leaf {
        relative: "../outside".into(),
        ..valid
    };
    assert!(store.append(&build, &[invalid]).is_err());
    let after = store.candidates(&stamp)?;
    assert!(Arc::ptr_eq(&before, &after));
    assert_eq!(after.len(), 1);
    Ok(())
}

#[test]
fn metadata_round_trips_through_append_page_and_subtree_replacement() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let meta = EntryMeta {
        created: Some(UNIX_EPOCH - Duration::new(7, 123)),
        accessed: Some(UNIX_EPOCH + Duration::new(8, 456)),
        hidden: true,
        readonly: true,
        system: Some(false),
        size: Some(u64::MAX),
        modified: Some(UNIX_EPOCH - Duration::new(2, 999_999_999)),
        is_placeholder: true,
    };
    let build = store.start(root.clone())?;
    let leaf = Leaf {
        relative: "meta.bin".into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta,
    };
    store.append(&build, std::slice::from_ref(&leaf))?;
    let stamp = store.seal(build)?;
    assert_eq!(store.leaf(&stamp, "meta.bin")?.unwrap().meta, meta);
    assert_eq!(store.page(&stamp, "", None)?[0].meta, meta);
    store.replace_subtrees(Update::Published(&stamp), ["meta.bin"], |_, emit| {
        emit(leaf.clone())
    })?;
    assert_eq!(store.leaf(&stamp, "meta.bin")?.unwrap().meta, meta);
    Ok(())
}

#[test]
fn symlink_kind_and_placeholder_metadata_round_trip_through_store_paths() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let link = Leaf {
        relative: "cloud/link".into(),
        kind: EntryKind::Symlink,
        id: root.id.clone(),
        meta: EntryMeta {
            is_placeholder: true,
            size: Some(0),
            ..EntryMeta::default()
        },
    };
    let build = store.start(root)?;
    store.append(&build, std::slice::from_ref(&link))?;
    let stamp = store.seal(build)?;
    assert_eq!(store.leaf(&stamp, "cloud/link")?.as_ref(), Some(&link));
    assert_eq!(store.page(&stamp, "", None)?, std::slice::from_ref(&link));
    assert_eq!(store.candidates(&stamp)?.parts(0).2, EntryKind::Symlink);

    store.replace_subtrees(Update::Published(&stamp), ["cloud"], |_, emit| {
        emit(link.clone())
    })?;
    assert_eq!(store.leaf(&stamp, "cloud/link")?.as_ref(), Some(&link));
    assert_eq!(store.page(&stamp, "", None)?, [link]);
    Ok(())
}

#[test]
fn release_memory_preserves_store_behavior() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root)?;
    let stamp = store.seal(build)?;
    store.release_memory()?;
    assert!(store.page(&stamp, "", None)?.is_empty());
    Ok(())
}

#[test]
fn trimming_reclaims_blob_space_without_touching_live_generation_or_policy() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;

    let old = store.start(root.clone())?;
    for batch in (0..512).collect::<Vec<_>>().chunks(CHUNK) {
        let leaves = batch
            .iter()
            .map(|index| Leaf {
                relative: format!("stale/{index:05}.txt"),
                kind: EntryKind::File,
                id: root.id.clone(),
                meta: EntryMeta::default(),
            })
            .collect::<Vec<_>>();
        store.append(&old, &leaves)?;
    }
    let old = store.seal(old)?;
    let blob_bytes = std::fs::read_dir(cache.path())?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "bin"))
        .map(|entry| entry.metadata().map(|meta| meta.len()))
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .sum::<u64>();
    assert!(blob_bytes > 0);
    assert!(store.space()?.bytes >= blob_bytes);
    let build = store.start(root.clone())?;
    store.append(
        &build,
        &[Leaf {
            relative: "live.txt".into(),
            kind: EntryKind::File,
            id: root.id.clone(),
            meta: EntryMeta::default(),
        }],
    )?;
    let live = store.seal(build)?;
    store.register(&fyler_fsops::index_io::IndexRoot {
        path: PathBuf::from(r"R:\generated-registration"),
        identity: root.id.clone(),
        volume: None,
    })?;
    let rule = super::super::exclusion::Rule {
        path: root.path.join("private"),
        scope: fyler_fsops::index_io::IndexRoot {
            path: root.path.clone(),
            identity: root.id.clone(),
            volume: None,
        },
    };
    store.exclude(&rule)?;
    let before = store.space()?;

    assert!(store.trim_one(&[&live])?);
    assert!(!store.trim_one(&[&live])?);
    assert!(store.page(&old, "", None).is_err());
    assert_eq!(store.page(&live, "", None)?[0].relative, "live.txt");
    assert_eq!(before.bytes - store.space()?.bytes, blob_bytes);

    let large = store.configure_space(1024 * 1024 * 1024, 256 * 1024 * 1024)?;
    assert!(large.limit > 512 * 1024 * 1024);
    assert_eq!(store.space()?, large);

    let reserved = store.configure_space(1, 2)?;
    assert_eq!(reserved.limit, reserved.bytes);
    assert_eq!(store.page(&live, "", None)?[0].relative, "live.txt");
    assert_eq!(store.registrations()?.len(), 1);
    assert_eq!(store.exclusions()?, [rule]);
    Ok(())
}

#[test]
fn reopens_disposable_cache_without_publishing_a_prior_session() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let item = Leaf {
        relative: "資料.txt".into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta: EntryMeta::default(),
    };
    store.append(&build, &[item])?;
    assert!(store.page(&build.0, "", None).is_err());
    let stamp = store.seal(build)?;
    assert_eq!(
        store.page(&stamp, "", Some("資料.txt"))?[0].relative,
        "資料.txt"
    );
    assert!(store.page(&stamp, "", Some("different.txt"))?.is_empty());
    let mut restarted = Store::open(cache.path())?;
    assert!(restarted.page(&stamp, "", None).is_err());
    assert!(restarted.trim_one(&[])?);
    assert!(!restarted.trim_one(&[])?);
    assert!(store.page(&stamp, "", None).is_err());
    let other = restarted.start(root.clone())?;
    let stamp = restarted.seal(other)?;
    assert!(restarted.page(&stamp, "", None)?.is_empty());
    assert!(!restarted.trim_one(&[&stamp])?);
    Ok(())
}

#[test]
fn deleted_base_paths_stay_tombstoned_through_lookup_children_directory_and_reopen() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let dir = Leaf {
        relative: "folder".into(),
        kind: EntryKind::Dir,
        id: FileIdentity {
            volume: root.id.volume,
            file: 77,
        },
        meta: EntryMeta::default(),
    };
    let leaf = |relative: &str, id: u128| Leaf {
        relative: relative.into(),
        kind: EntryKind::File,
        id: FileIdentity {
            volume: root.id.volume,
            file: id,
        },
        meta: EntryMeta::default(),
    };
    store.append(
        &build,
        &[
            dir,
            leaf("folder/child", 78),
            leaf("folder!sibling", 79),
            leaf("folder0/sibling", 80),
        ],
    )?;
    let stamp = store.seal(build)?;
    store.replace_subtrees(Update::Published(&stamp), ["folder"], |_, _| Ok(()))?;
    assert!(store.leaf(&stamp, "folder")?.is_none());
    assert!(store.leaf(&stamp, "folder/child")?.is_none());
    assert_eq!(store.children(&stamp, "")?, [("folder!sibling".into(), 79)]);
    assert_eq!(
        store.children(&stamp, "folder0")?,
        [("folder0/sibling".into(), 80)]
    );
    assert!(store.children(&stamp, "folder")?.is_empty());
    assert_eq!(store.directory(&stamp, 77)?, None);

    store.checkpoint(&stamp, b"policy", 1, 42, 0)?;
    drop(store);
    let store = Store::open(cache.path())?;
    let (restored_stamp, ..) = store
        .resume(&root, b"policy")?
        .context("Missing checkpoint")?;
    assert!(store.leaf(&restored_stamp, "folder")?.is_none());
    assert!(store.leaf(&restored_stamp, "folder/child")?.is_none());
    assert!(store.children(&restored_stamp, "folder")?.is_empty());
    assert_eq!(store.directory(&restored_stamp, 77)?, None);
    Ok(())
}

#[test]
fn building_subtree_replacement_invalidates_snapshot_and_seal_invalidates_building_snapshot()
-> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let file = |relative: &str| Leaf {
        relative: relative.into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta: EntryMeta::default(),
    };
    store.append(&build, &[file("folder/old")])?;
    let partial = store.building_stamp(&build);
    let before = store.candidates(&partial)?;
    store.replace_subtrees(Update::Building(&build), ["folder"], |_, emit| {
        emit(file("folder/new"))
    })?;
    let after = store.candidates(&partial)?;
    assert!(!Arc::ptr_eq(&before, &after));
    assert_eq!(after.len(), 1);
    assert_eq!(after.relative(0), "folder/new");
    let sealed = store.seal(build)?;
    assert!(store.candidates(&partial).is_err());
    assert_eq!(store.candidates(&sealed)?.relative(0), "folder/new");
    Ok(())
}

#[test]
fn subtree_replacement_is_scoped_and_rolls_back_on_invalid_population() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut storage = Store::open(cache.path())?;
    let build = storage.start(root.clone())?;
    let file = |relative: &str| Leaf {
        relative: relative.into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta: EntryMeta::default(),
    };
    storage.append(
        &build,
        &[
            file("src"),
            file("src/old.txt"),
            file("src/deep/old.txt"),
            file("src!mark/keep.txt"),
            file("src-old/keep.txt"),
            file("src0/keep.txt"),
            file("other.txt"),
        ],
    )?;
    let stamp = storage.seal(build)?;
    let before = storage.candidates(&stamp)?;
    assert!(
        storage
            .replace_subtrees(
                Update::Published(&stamp),
                ["other.txt", "src"],
                |path, emit| {
                    if path == "other.txt" {
                        return Ok(());
                    }
                    emit(file("src/new.txt"))?;
                    emit(file("outside.txt"))
                }
            )
            .is_err()
    );
    assert!(storage.leaf(&stamp, "src/old.txt")?.is_some());
    assert!(storage.leaf(&stamp, "src/new.txt")?.is_none());
    assert!(Arc::ptr_eq(&before, &storage.candidates(&stamp)?));

    storage.replace_subtrees(
        Update::Published(&stamp),
        ["src", "src/deep", "src"],
        |_, emit| {
            emit(file("src"))?;
            emit(file("src/new.txt"))
        },
    )?;
    assert!(storage.leaf(&stamp, "src/old.txt")?.is_none());
    assert!(storage.leaf(&stamp, "src/deep/old.txt")?.is_none());
    assert!(storage.leaf(&stamp, "src/new.txt")?.is_some());
    assert!(storage.leaf(&stamp, "src-old/keep.txt")?.is_some());
    assert!(storage.leaf(&stamp, "src0/keep.txt")?.is_some());
    assert!(storage.leaf(&stamp, "src!mark/keep.txt")?.is_some());
    assert!(storage.leaf(&stamp, "other.txt")?.is_some());
    let names = |rows: &Candidates| {
        let mut names = (0..rows.len())
            .map(|i| rows.relative(i))
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let updated = storage.candidates(&stamp)?;
    assert_eq!(
        names(&updated)
            .iter()
            .map(String::as_str)
            .collect::<Vec<&str>>(),
        [
            "other.txt",
            "src",
            "src!mark/keep.txt",
            "src-old/keep.txt",
            "src/new.txt",
            "src0/keep.txt"
        ]
    );
    assert!(names(&before).iter().any(|p| p == "src/deep/old.txt"));
    storage.replace_subtrees(Update::Published(&stamp), ["src"], |_, emit| {
        emit(Leaf {
            meta: EntryMeta {
                modified: Some(std::time::UNIX_EPOCH),
                ..EntryMeta::default()
            },
            ..file("src")
        })?;
        emit(Leaf {
            meta: EntryMeta {
                modified: Some(std::time::UNIX_EPOCH),
                ..EntryMeta::default()
            },
            ..file("src/new.txt")
        })
    })?;
    assert!(Arc::ptr_eq(&updated, &storage.candidates(&stamp)?));
    storage.release_memory()?;
    let restored = storage.candidates(&stamp)?;
    assert_eq!(names(&updated), names(&restored));
    Ok(())
}

#[test]
fn partial_stamp_pages_only_until_its_build_is_sealed() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut storage = Store::open(cache.path())?;
    let build = storage.start(root.clone())?;
    let partial = storage.building_stamp(&build);
    let file = Leaf {
        relative: "visible.txt".into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta: EntryMeta::default(),
    };
    storage.append(&build, std::slice::from_ref(&file))?;
    assert_eq!(storage.page(&partial, "", None)?[0].relative, "visible.txt");
    assert!(storage.leaf(&partial, "visible.txt").is_err());
    assert!(
        storage
            .replace_subtrees(Update::Published(&partial), ["visible.txt"], |_, _| Ok(()))
            .is_err()
    );
    let complete = storage.seal(build)?;
    assert!(storage.page(&partial, "", None).is_err());
    assert_eq!(
        storage.page(&complete, "", None)?[0].relative,
        "visible.txt"
    );
    Ok(())
}

#[test]
fn registration_is_explicit_and_keeps_original_volume_identity() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let mut store = Store::open(cache.path())?;
    assert!(store.registrations()?.is_empty());
    let root = fyler_fsops::index_io::IndexRoot {
        path: PathBuf::from(r"R:\this-generated-registration-is-never-opened"),
        identity: FileIdentity { volume: 7, file: 9 },
        volume: Some(PathBuf::from("generated-device")),
    };
    store.register(&root)?;
    let mut reopened = Store::open(cache.path())?;
    assert_eq!(
        reopened.registrations()?.as_slice(),
        std::slice::from_ref(&root)
    );
    assert!(reopened.unregister(root.path.to_str().unwrap())?);
    assert!(reopened.registrations()?.is_empty());
    Ok(())
}

#[test]
fn invalid_leaf_rolls_back_whole_chunk_and_existing_database_is_not_consumed() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut storage = Store::open(cache.path())?;
    let build = storage.start(root.clone())?;
    let file = |name: &str| Leaf {
        relative: name.into(),
        kind: EntryKind::File,
        id: root.id.clone(),
        meta: EntryMeta::default(),
    };
    assert!(
        storage
            .append(&build, &[file("valid.txt"), file("../other")])
            .is_err()
    );
    let complete = storage.seal(build)?;
    assert!(storage.page(&complete, "", None)?.is_empty());

    let other = tempfile::tempdir()?;
    let db = Connection::open(other.path().join(LEGACY))?;
    db.execute("CREATE TABLE preserved(id INTEGER)", [])?;
    assert!(Store::open(other.path()).is_err());
    let existing: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name='preserved'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(existing, 1);
    Ok(())
}
#[test]
fn checkpoint_reopens_only_for_exact_scope_and_policy_and_trim_invalidates_it() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let (_fixture, root) = scope()?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(root.clone())?;
    let directory_id = FileIdentity {
        volume: root.id.volume,
        file: 77,
    };
    store.append(
        &build,
        &[
            Leaf {
                relative: "folder".into(),
                kind: EntryKind::Dir,
                id: directory_id,
                meta: EntryMeta::default(),
            },
            Leaf {
                relative: "folder/file.txt".into(),
                kind: EntryKind::File,
                id: root.id.clone(),
                meta: EntryMeta::default(),
            },
        ],
    )?;
    let stamp = store.seal(build)?;
    let policy = b"effective policy";
    store.checkpoint(&stamp, policy, u64::MAX, 123, u64::MAX)?;
    drop(store);

    let mut reopened = Store::open(cache.path())?;
    assert!(reopened.resume(&root, b"different policy")?.is_none());
    let mut changed = root.clone();
    changed.id.file ^= 1;
    assert!(reopened.resume(&changed, policy)?.is_none());
    let (resumed, journal, next, inaccessible) = reopened
        .resume(&root, policy)?
        .context("Expected checkpoint")?;
    assert_eq!((journal, next, inaccessible), (u64::MAX, 123, u64::MAX));
    assert_eq!(reopened.directory(&resumed, 77)?, Some("folder".into()));

    // Subtree updates on a resumed generation must work before populating
    // the in-memory candidate cache.
    reopened.replace_subtrees(Update::Published(&resumed), ["folder"], |_, emit| {
        emit(Leaf {
            relative: "folder/new.txt".into(),
            kind: EntryKind::File,
            id: root.id.clone(),
            meta: EntryMeta::default(),
        })
    })?;
    assert_eq!(reopened.candidates(&resumed)?.relative(0), "folder/new.txt");
    assert!(reopened.trim_one(&[])?);
    assert!(reopened.candidates(&resumed).is_err());
    assert!(reopened.resume(&root, policy)?.is_none());
    Ok(())
}

#[test]
fn cache_shape_can_be_rebuilt_but_missing_privacy_policy_cannot_be_invented() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (root, scope) = scope()?;
    let mut db = Store::open(dir.path())?;
    let rule = super::super::exclusion::Rule {
        path: root.path().join("generated-excluded"),
        scope: fyler_fsops::index_io::IndexRoot {
            path: root.path().to_owned(),
            identity: scope.id.clone(),
            volume: None,
        },
    };
    db.exclude(&rule)?;
    let old = db.start(scope.clone())?;
    db.append(
        &old,
        &[Leaf {
            relative: "old.txt".into(),
            kind: EntryKind::File,
            id: scope.id.clone(),
            meta: EntryMeta::default(),
        }],
    )?;
    let old = db.seal(old)?;
    db.db.pragma_update(None, "user_version", 4)?;
    drop(db);
    let db = Store::open(dir.path())?;
    assert_eq!(db.exclusions()?, [rule]);
    assert!(db.page(&old, "", None).is_err());
    db.policy.execute_batch("DROP TABLE exclusion;")?;
    drop(db);
    assert!(Store::open(dir.path()).is_err());
    let raw = Connection::open(dir.path().join(POLICY))?;
    let still_missing: i64 = raw.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name='exclusion'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(still_missing, 0);
    Ok(())
}

#[test]
fn heavily_damaged_candidates_rebuild_without_touching_routes_or_exclusions() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (directory, source) = scope()?;
    let mut store = Store::open(home.path())?;
    let exclusion = super::super::exclusion::Rule {
        path: directory.path().join("private"),
        scope: fyler_fsops::index_io::IndexRoot {
            path: directory.path().to_owned(),
            identity: source.id.clone(),
            volume: None,
        },
    };
    let registration = fyler_fsops::index_io::IndexRoot {
        path: PathBuf::from(r"R:\generated-never-opened"),
        identity: FileIdentity {
            volume: 47,
            file: 91,
        },
        volume: Some(PathBuf::from("fixture-volume")),
    };
    store.exclude(&exclusion)?;
    store.register(&registration)?;
    let build = store.start(source)?;
    let old = store.seal(build)?;
    drop(store);

    let malformed = b"generated invalid bytes; preserve the physical file";
    let primary = home.path().join(CANDIDATES[0]);
    std::fs::write(&primary, malformed)?;
    let store = Store::open(home.path())?;
    assert!(home.path().join(CANDIDATES[1]).is_file());
    assert_eq!(std::fs::read(primary)?, malformed);
    assert_eq!(store.exclusions()?, [exclusion]);
    assert_eq!(store.registrations()?, [registration]);
    assert!(store.page(&old, "", None).is_err());
    drop(store);

    // The two recovery slots are bounded; never delete evidence or fall
    // back to a stale prior route list to make a successful result.
    for slot in [CANDIDATES[1], CANDIDATES[2]] {
        std::fs::write(home.path().join(slot), malformed)?;
    }
    assert!(Store::open(home.path()).is_err());
    Ok(())
}

#[test]
fn legacy_policy_migrates_once_and_is_never_reimported_after_loss() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (directory, source) = scope()?;
    let path = home.path().join(LEGACY);
    let old = Connection::open(&path)?;
    old.pragma_update(None, "application_id", LEGACY_ID)?;
    old.pragma_update(None, "user_version", 2)?;
    old.execute_batch(SCHEMA)?;
    old.execute_batch(EXCLUSION_SCHEMA)?;
    old.execute_batch(REGISTRATION_SCHEMA)?;
    let excluded = directory.path().join("legacy-private");
    old.execute(
        "INSERT INTO exclusion VALUES(?1,?2,?3,NULL)",
        params![
            excluded.to_str(),
            directory.path().to_str(),
            id_bytes(&source.id)
        ],
    )?;
    drop(old);
    let mut store = Store::open(home.path())?;
    assert_eq!(store.exclusions()?[0].path, excluded);
    assert!(home.path().join(POLICY_ESTABLISHED).is_file());
    assert!(store.include(&excluded)?);
    drop(store);

    // The previous format's unchanged rule list is not a valid fallback
    // for the current policy, which has since been edited.
    let current = Store::open(home.path())?;
    assert!(current.exclusions()?.is_empty());
    drop(current);
    std::fs::remove_file(home.path().join(POLICY))?;
    assert!(Store::open(home.path()).is_err());
    assert!(!home.path().join(POLICY).exists());
    assert!(path.is_file());
    Ok(())
}

#[test]
fn unrelated_or_transiently_locked_db_does_not_start_a_fallback_scan() -> Result<()> {
    let home = tempfile::tempdir()?;
    let store = Store::open(home.path())?;
    let mut concurrent = Connection::open(home.path().join(CANDIDATES[0]))?;
    let lock = concurrent.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    assert!(Store::open(home.path()).is_err());
    assert!(!home.path().join(CANDIDATES[1]).exists());
    drop(lock);
    drop(store);
    concurrent.execute_batch("PRAGMA application_id=123; PRAGMA user_version=31;")?;
    drop(concurrent);
    assert!(Store::open(home.path()).is_err());
    assert!(!home.path().join(CANDIDATES[1]).exists());
    Ok(())
}
