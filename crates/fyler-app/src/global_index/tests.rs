use super::*;
/// Opt-in benchmark over an immutable, locally captured database.
#[cfg(all(windows, target_env = "msvc"))]
#[test]
#[ignore = "requires an explicitly supplied read-only filename index snapshot"]
fn benchmark_immutable_native_index() -> Result<()> {
    let path =
        PathBuf::from(std::env::var_os("FYLER_INDEX_BENCH_SNAPSHOT").context("snapshot required")?);
    let (store, stamp, count) = Store::benchmark_snapshot(&path)?;
    let root = IndexRoot {
        path: stamp.scope.path.clone(),
        identity: stamp.scope.id.clone(),
        volume: None,
    };
    ensure!(root.current(), "snapshot root not current");
    let watch_dir = tempfile::tempdir()?;
    let watcher = IndexWatch::start(&generated_root(watch_dir.path()), Exclusions::default())?;
    let handle = Handle::new();
    let mut live = Live::new(root, handle.shared.policy.lease());
    live.ready = Some((stamp, watcher.lease()));
    live.watcher = Some(watcher);
    live.complete = true;
    handle.shared.update(|v| v.status = Status::Available);
    let mut feed = QueryFeed::new();
    for round in 0..4 {
        handle.query("");
        feed.tick(&handle.shared, &store, [&live]);
        let started = Instant::now();
        handle.query("wezterm");
        let shared = handle.shared.clone();
        let monitor = std::thread::spawn(move || {
            let mut first = None;
            let mut last = Vec::new();
            let mut updates = 0;
            loop {
                let snap = shared.snapshot.lock().unwrap().clone();
                if snap.query == "wezterm"
                    && snap.request == shared.requests.load(Ordering::Acquire)
                {
                    let rows = snap
                        .results
                        .iter()
                        .map(|h| h.relative.clone())
                        .collect::<Vec<_>>();
                    if !rows.is_empty() {
                        first.get_or_insert(started.elapsed().as_micros());
                    }
                    if rows != last {
                        updates += 1;
                        last = rows;
                    }
                    if !snap.searching {
                        return (
                            first,
                            started.elapsed().as_micros(),
                            updates,
                            last.len(),
                            snap.query_note,
                        );
                    }
                }
                if started.elapsed() > Duration::from_secs(30) {
                    panic!("benchmark exceeded 30s");
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        loop {
            feed.tick(&handle.shared, &store, [&live]);
            if feed.progress.finished || started.elapsed() > Duration::from_secs(30) {
                break;
            }
            if !feed.continue_now {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let (first, stable, updates, hits, note) = monitor.join().expect("benchmark monitor");
        eprintln!(
            "INDEXBENCH rows={count} round={round} first_us={first:?} stable_us={stable} updates={updates} visible={hits} note={note:?}"
        );
    }
    Ok(())
}

fn generated_root(path: &std::path::Path) -> IndexRoot {
    IndexRoot {
        path: path.to_owned(),
        identity: fyler_fsops::catalog::current_root_identity(path).unwrap(),
        volume: None,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn help_shortcut_leaves_glob_and_regex_question_marks_alone() {
    assert!(!query_uses_question_mark(""));
    assert!(!query_uses_question_mark("quarterly report"));
    assert!(query_uses_question_mark("re:"));
    assert!(query_uses_question_mark("scope:pc glob:*.txt"));
    assert!(query_uses_question_mark(
        r#"in:"C:\Files and folders" path:re:x"#
    ));
}

#[cfg(windows)]
#[test]
fn writes_during_build_preserve_the_index_and_reconcile_new_names() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let path = root.path.join("busy.txt");
    std::fs::write(&path, "x")?;
    for i in 0..400 {
        std::fs::write(root.path.join(format!("seed-{i:03}.txt")), "seed")?;
    }
    let policy = Policy::default();
    let mut live = Live::new(root.clone(), policy.lease());
    let watcher = IndexWatch::start(&root, Exclusions::default())?;
    let before = watcher.lease();
    live.watcher = Some(watcher);
    let mut store = Store::open(cache.path())?;
    let mut wrote = false;

    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || {
            if !wrote {
                std::fs::write(&path, "updated during enumeration")?;
                std::fs::write(root.path.join("new.txt"), "new")?;
                for i in 0..400 {
                    std::fs::write(root.path.join(format!("churn-{i:03}.txt")), "new")?;
                }
                wrote = true;
                let deadline = Instant::now() + Duration::from_secs(3);
                while before.current() {
                    ensure!(Instant::now() < deadline, "No filesystem notification");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Ok(())
        },
        |_, _, _| {},
    )?;
    assert!(live.ready());
    let stamp = &live.ready.as_ref().unwrap().0;
    assert!(store.leaf(stamp, "new.txt")?.is_some());
    assert!(store.leaf(stamp, "churn-399.txt")?.is_some());
    let mut results = SearchProgress::default();
    search_step(
        &store,
        &[live],
        "size:>1B exact:busy.txt",
        &mut results,
        || true,
    )?;
    assert_eq!(results.hits.len(), 1);
    assert_eq!(results.hits[0].relative, "busy.txt");
    Ok(())
}

#[test]
fn committed_build_batches_are_searchable_before_sealing() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    for i in 0..400 {
        std::fs::write(root.path.join(format!("partial-{i:04}.txt")), "partial")?;
    }
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    let mut found = false;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |db, _, provisional| {
            if found {
                return;
            }
            let stamp = &provisional.ready.as_ref().unwrap().0;
            let page = db.page(stamp, "", None).expect("building page");
            let leaf = page.first().expect("committed build rows");
            let mut progress = SearchProgress::default();
            let incomplete = search_step(
                db,
                [provisional],
                &format!("exact:{}", leaf.relative),
                &mut progress,
                || true,
            )
            .expect("partial search");
            assert!(incomplete);
            assert_eq!(progress.hits.len(), 1);
            found = true;
        },
    )?;
    assert!(found);
    assert!(live.ready());
    Ok(())
}

#[test]
fn a_second_change_during_reconciliation_is_not_lost() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let (stamp, lease) = live.ready.clone().unwrap();
    std::fs::write(root.path.join("first.txt"), "first")?;
    let wait = |lease: &IndexLease| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while lease.current() {
            assert!(
                Instant::now() < deadline,
                "watcher did not deliver a change"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait(&lease);
    let next = live.watcher.as_ref().unwrap().lease();
    let wrote = std::cell::Cell::new(false);
    let applied = apply_changes(&mut store, &mut live, None, || {
        if !wrote.replace(true) {
            std::fs::write(root.path.join("second.txt"), "second").unwrap();
            wait(&next);
        }
        true
    })?;
    assert!(!applied.current());
    live.ready = Some((stamp.clone(), applied));
    assert!(reconcile(&mut store, &mut live, || true)?);
    assert!(store.leaf(&stamp, "first.txt")?.is_some());
    assert!(store.leaf(&stamp, "second.txt")?.is_some());
    Ok(())
}
#[test]
fn unrelated_watcher_updates_do_not_withhold_path_query_results() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let query = ".config/nvim";
    let target = root.path.join(query);
    std::fs::create_dir_all(&target)?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.query(query);
    feed.tick(&handle.shared, &store, [&live]);
    assert!(!handle.snapshot().searching);
    assert_eq!(handle.snapshot().results[0].relative, query);

    let (_, old_lease) = live.ready.clone().unwrap();
    std::fs::write(root.path.join("unrelated.txt"), "")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while old_lease.current() {
        ensure!(Instant::now() < deadline, "watcher missed unrelated update");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(reconcile(&mut store, &mut live, || true)?);
    feed.tick(&handle.shared, &store, [&live]);
    assert!(!handle.snapshot().searching);
    assert_eq!(handle.snapshot().results[0].relative, query);

    let (_, old_lease) = live.ready.clone().unwrap();
    std::fs::remove_dir(&target)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while old_lease.current() {
        ensure!(
            Instant::now() < deadline,
            "watcher missed relevant deletion"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(reconcile(&mut store, &mut live, || true)?);
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].relative, query);
    handle.refresh();
    feed.tick(&handle.shared, &store, [&live]);
    assert!(handle.snapshot().results.is_empty());
    Ok(())
}

#[test]
fn watched_file_changes_advance_a_persistent_store_without_replaying_uncertain_events() -> Result<()>
{
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let policy = Policy::default();
    let mut live = Live::new(root.clone(), policy.lease());
    std::fs::write(root.path.join("old.txt"), "old")?;
    std::fs::write(root.path.join("delete.txt"), "delete")?;
    std::fs::create_dir_all(root.path.join("nested/deep"))?;
    std::fs::write(root.path.join("nested/deep/remove.txt"), "gone")?;
    std::fs::write(root.path.join("nested/deep/keep.txt"), "kept")?;
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let stamp = live.ready.as_ref().unwrap().0.clone();
    let mut old = SearchProgress::default();
    search_step(
        &store,
        std::slice::from_ref(&live),
        "exact:old.txt",
        &mut old,
        || true,
    )?;
    let held = old.hits[0].clone();
    std::fs::rename(root.path.join("old.txt"), root.path.join("renamed.txt"))?;
    std::fs::write(root.path.join("new.txt"), "new")?;
    std::fs::remove_file(root.path.join("delete.txt"))?;
    std::fs::rename(root.path.join("nested"), root.path.join("moved"))?;
    std::fs::remove_file(root.path.join("moved/deep/remove.txt"))?;
    for _ in 0..100 {
        reconcile(&mut store, &mut live, || true)?;
        if live.ready()
            && store.leaf(&stamp, "renamed.txt")?.is_some()
            && store.leaf(&stamp, "moved/deep/keep.txt")?.is_some()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(held.relative, "old.txt");
    assert!(live.ready());
    assert_eq!(
        live.ready.as_ref().unwrap().0.generation(),
        stamp.generation()
    );
    assert!(store.leaf(&stamp, "delete.txt")?.is_none());
    assert!(store.leaf(&stamp, "old.txt")?.is_none());
    std::fs::write(root.path.join("old.txt"), "replacement")?;
    assert_eq!(std::fs::read_to_string(held.path())?, "replacement");
    assert!(store.leaf(&stamp, "new.txt")?.is_some());
    assert!(store.leaf(&stamp, "nested/deep/keep.txt")?.is_none());

    assert!(store.leaf(&stamp, "moved/deep/remove.txt")?.is_none());
    assert!(store.leaf(&stamp, "moved/deep/keep.txt")?.is_some());
    std::fs::create_dir(root.path.join("not-a-leaf"))?;
    for _ in 0..100 {
        reconcile(&mut store, &mut live, || true)?;
        if live.ready() && store.leaf(&stamp, "not-a-leaf")?.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(live.ready());
    assert!(store.leaf(&stamp, "not-a-leaf")?.is_some());
    Ok(())
}

#[test]
fn sleep_or_media_revision_discards_an_existing_generation() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    std::fs::write(root.path.join("fixture.txt"), "before")?;
    let policy = Policy::default();
    let mut live = Live::new(root.clone(), policy.lease());
    // A generated old epoch rather than touching global state used by other tests.
    let hit = {
        live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
        let mut store = Store::open(cache.path())?;
        build(
            &mut store,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {},
        )?;
        let mut result = SearchProgress::default();
        search_step(&store, [&live], "exact:fixture.txt", &mut result, || true)?;
        result.hits[0].clone()
    };
    let former = live.ready.as_ref().unwrap().0.clone();
    live.revision = live.revision.wrapping_sub(1);
    assert_eq!(hit.relative, "fixture.txt");
    assert!(!live.ready());
    let mut reopened = Store::open(cache.path())?;
    assert!(reopened.page(&former, "", None).is_err());
    assert!(reconcile(&mut reopened, &mut live, || true).is_err());
    assert!(
        build(
            &mut reopened,
            &mut live,
            &Exclusions::default(),
            || true,
            || Ok(()),
            |_, _, _| {}
        )
        .is_err()
    );
    drop(live);
    std::fs::rename(root.path.join("fixture.txt"), root.path.join("offline.txt"))?;
    let mut rebuilt = Live::new(root.clone(), policy.lease());
    rebuilt.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    build(
        &mut reopened,
        &mut rebuilt,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut returned = SearchProgress::default();
    search_step(
        &reopened,
        [&rebuilt],
        "exact:fixture.txt",
        &mut returned,
        || true,
    )?;
    assert!(returned.hits.is_empty());
    let mut returned = SearchProgress::default();
    search_step(
        &reopened,
        [&rebuilt],
        "exact:offline.txt",
        &mut returned,
        || true,
    )?;
    assert_eq!(returned.hits.len(), 1);
    Ok(())
}

#[test]
fn verified_next_page_and_metadata_criteria_never_mix_or_repeat_hits() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let policy = Policy::default();
    let mut live = Live::new(root.clone(), policy.lease());
    live.registered = true;
    for i in 0..(MAX_RESULTS + 7) {
        std::fs::write(
            root.path.join(format!("報告-{i:04}.pdf")),
            "bounded generated data",
        )?;
    }
    std::fs::write(root.path.join("報告-tiny.pdf"), "x")?;
    std::fs::write(root.path.join("報告-large.txt"), "bounded generated data")?;
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    let query = "scope:registered ext:pdf size:>1B contains:報告";
    handle.query(query);
    feed.tick(&handle.shared, &store, [&live]);
    while feed.continue_now {
        feed.tick(&handle.shared, &store, [&live]);
    }
    let first = handle.snapshot();
    assert!(first.more);
    assert_eq!(first.results.len(), MAX_RESULTS);
    assert!(handle.next_page());
    assert!(!handle.next_page());
    assert!(handle.snapshot().results.is_empty());
    feed.tick(&handle.shared, &store, [&live]);
    let last = handle.snapshot();
    assert_eq!(last.page, 1);
    assert!(!last.more);
    assert_eq!(last.results.len(), 7);
    assert!(
        last.results
            .iter()
            .all(|hit| first.results.iter().all(|other| hit.path() != other.path()))
    );
    handle.query("scope:registered not-found");
    feed.tick(&handle.shared, &store, [&live]);
    assert!(handle.snapshot().results.is_empty());
    assert_eq!(handle.snapshot().page, 0);
    Ok(())
}

#[test]
fn exclusion_withdraws_held_results_rebuilds_and_is_reversible() -> Result<()> {
    let home = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let root = generated_root(home.path());
    let excluded = home.path().join("quiet");
    let neighbor = home.path().join("quiet-neighbor");
    std::fs::create_dir(&excluded)?;
    std::fs::create_dir(&neighbor)?;
    std::fs::write(excluded.join("same.txt"), "generated private fixture")?;
    std::fs::write(neighbor.join("same.txt"), "generated visible fixture")?;
    assert!(Rule::admit(outside.path().to_owned(), std::slice::from_ref(&root)).is_err());
    let rule = Rule::admit(excluded.clone(), std::slice::from_ref(&root))?;
    assert!(rule.overlaps(&generated_root(&excluded)));
    assert!(!rule.overlaps(&generated_root(&neighbor)));
    let policy = Policy::default();
    let first = policy.lease();
    let mut live = Live::new(root.clone(), first);
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut db = Store::open(cache.path())?;
    build(
        &mut db,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut state = SearchProgress::default();
    search_step(
        &db,
        std::slice::from_ref(&live),
        "exact:same.txt",
        &mut state,
        || true,
    )?;
    assert_eq!(state.hits.len(), 2);
    let held = state
        .hits
        .iter()
        .find(|h| h.path().starts_with(&excluded))
        .unwrap()
        .clone();
    policy.invalidate();
    assert!(!live.ready());
    assert!(held.path().starts_with(&excluded));
    state = SearchProgress::default();
    search_step(
        &db,
        std::slice::from_ref(&live),
        "exact:same.txt",
        &mut state,
        || true,
    )?;
    assert!(state.hits.is_empty());

    db.exclude(&rule)?;
    drop(db);
    let mut db = Store::open(cache.path())?;
    assert_eq!(db.exclusions()?.as_slice(), std::slice::from_ref(&rule));
    let mut modified = Live::new(root.clone(), policy.lease());
    modified.watcher = Some(IndexWatch::start(
        &root,
        Exclusions::new(vec![excluded.clone()], false),
    )?);
    build(
        &mut db,
        &mut modified,
        &Exclusions::new(vec![excluded.clone()], false),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut state = SearchProgress::default();
    search_step(
        &db,
        std::slice::from_ref(&modified),
        "exact:same.txt",
        &mut state,
        || true,
    )?;
    assert_eq!(
        state.hits.iter().map(Hit::path).collect::<Vec<_>>(),
        [neighbor.join("same.txt")]
    );
    assert!(db.include(&excluded)?);
    policy.invalidate();
    assert!(db.exclusions()?.is_empty());
    let mut restored = Live::new(root.clone(), policy.lease());
    restored.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    build(
        &mut db,
        &mut restored,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut state = SearchProgress::default();
    search_step(
        &db,
        std::slice::from_ref(&restored),
        "exact:same.txt",
        &mut state,
        || true,
    )?;
    assert_eq!(state.hits.len(), 2);
    assert!(excluded.join("same.txt").is_file());
    Ok(())
}

#[test]
fn latest_query_is_atomic_and_contiguous_names_win() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    std::fs::create_dir(root.path.join("src"))?;
    for name in [
        "a-w-e-z-t-e-r-m.txt",
        "wezterm.exe",
        "wezterm.txt",
        "wézterm.txt",
        "other.txt",
        "wezt.txt",
        "fyle.txt",
        "fyler.txt",
        "we.txt",
        "w-e.txt",
        "w.e.txt",
        "src/Main.rs",
        "main.rs",
        "Σigma.txt",
        "src/ςigma.txt",
    ] {
        std::fs::write(root.path.join(name), "")?;
    }
    let handle = Handle::new();
    let mut live = Live::new(root.clone(), handle.shared.policy.lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    handle.shared.update(|v| v.status = Status::Available);
    let mut feed = QueryFeed::new();
    let settle = |feed: &mut QueryFeed, text: &str| {
        for _ in 0..40 {
            feed.tick(&handle.shared, &store, [&live]);
            let snap = handle.snapshot();
            if handle.current_snapshot(&snap) && snap.query == text && !snap.searching {
                return snap;
            }
            assert!(!handle.current_snapshot(&snap) || snap.query == text);
        }
        panic!("latest query did not settle");
    };
    // Rapid typing must not authorize a result from an earlier request.
    for q in ["w", "we", "wez", "wezt", "wezte", "wezter", "wezterm"] {
        handle.query(q);
    }
    let result = settle(&mut feed, "wezterm");
    assert!(result.results[0].relative.starts_with("wezterm"));
    assert!(
        result.results.iter().any(|h| h.relative == "wézterm.txt"),
        "fuzzy matching must preserve Unicode normalization"
    );
    handle.query("fyle");
    let fyle = settle(&mut feed, "fyle");
    assert!(
        fyle.results.iter().any(|hit| hit.relative == "fyle.txt")
            && fyle.results.iter().any(|hit| hit.relative == "fyler.txt")
    );
    handle.query("fyler");
    let fyler = settle(&mut feed, "fyler");
    assert!(fyler.results.iter().any(|hit| hit.relative == "fyler.txt"));
    feed.tick(&handle.shared, &store, [&live]);
    let fyler = handle.snapshot();
    assert!(handle.current_snapshot(&fyler) && !fyler.searching);
    assert!(fyler.results.iter().any(|hit| hit.relative == "fyler.txt"));
    handle.query("we");
    let we = settle(&mut feed, "we");
    assert!(we.results.iter().any(|hit| hit.relative == "we.txt"));
    for (query, expected) in [("w-e", "w-e.txt"), ("w.e", "w.e.txt")] {
        handle.query(query);
        let result = settle(&mut feed, query);
        assert!(result.results.iter().any(|hit| hit.relative == expected));
    }
    for (query, expected) in [
        ("src/Main.rs", "src/Main.rs"),
        ("src/main.rs", "src/Main.rs"),
        (".rs", "src/Main.rs"),
    ] {
        handle.query(query);
        let result = settle(&mut feed, query);
        assert!(
            result.results.iter().any(|hit| hit.relative == expected),
            "{query}"
        );
    }
    handle.query("src/MAIN.rs$");
    assert!(settle(&mut feed, "src/MAIN.rs$").results.is_empty());
    for query in ["exact:Main.rs", "contains:Main"] {
        handle.query(query);
        let result = settle(&mut feed, query);
        assert!(
            result
                .results
                .iter()
                .any(|hit| hit.relative.ends_with("Main.rs"))
        );
        assert!(
            result
                .results
                .iter()
                .all(|hit| !hit.relative.ends_with("main.rs"))
        );
    }
    handle.query("Σigma");
    let greek = settle(&mut feed, "Σigma");
    assert!(
        greek.results.iter().any(|hit| hit.relative == "Σigma.txt")
            && greek
                .results
                .iter()
                .all(|hit| hit.relative != "src/ςigma.txt")
    );
    let query = Query::parse("wezterm")?;
    assert!(
        result
            .results
            .iter()
            .all(|h| Ranker::new().rank(&query, &h.root, &h.relative).is_some())
    );
    let unfiltered = |text: &str| -> Result<Vec<String>> {
        let parsed = Query::parse(text)?;
        let mut ranker = Ranker::new();
        let stamp = &live.ready.as_ref().unwrap().0;
        let mut all = store
            .page(stamp, "", None)?
            .into_iter()
            .filter_map(|leaf| {
                ranker
                    .rank(&parsed, &root, &leaf.relative)
                    .map(|rank| (rank, leaf.relative))
            })
            .collect::<Vec<_>>();
        all.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(all.into_iter().map(|(_, relative)| relative).collect())
    };
    let names = |snapshot: &Snapshot| {
        snapshot
            .results
            .iter()
            .map(|hit| hit.relative.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&result), unfiltered("wezterm")?);
    for text in ["w", "we", "wez", "wezt", "wezterm", "we", "We", "wéz"] {
        handle.query(text);
        assert_eq!(names(&settle(&mut feed, text)), unfiltered(text)?, "{text}");
    }
    assert!(
        result
            .results
            .iter()
            .any(|hit| hit.relative == "a-w-e-z-t-e-r-m.txt"),
        "gapped fuzzy matches remain available"
    );
    let saved = result.clone();
    let rooted = format!("{}/wezterm", root.path.to_string_lossy().replace('\\', "/"));
    handle.query(&rooted);
    let rooted_results = settle(&mut feed, &rooted);
    assert!(!rooted_results.results.is_empty());
    assert_eq!(names(&rooted_results), unfiltered(&rooted)?);
    for q in ["wezter", "wezte", "wezt"] {
        handle.query(q);
    }
    assert!(!handle.current_snapshot(&saved));
    let result = settle(&mut feed, "wezt");
    assert!(result.results.iter().any(|h| h.relative == "wezt.txt"));
    handle.query("wezterm");
    assert!(
        !handle.current_snapshot(&saved),
        "A→B→A never revives an earlier search"
    );
    let result = settle(&mut feed, "wezterm");
    assert!(result.results.iter().all(|h| h.relative != "wezt.txt"));
    handle.query("");
    assert!(
        handle.snapshot().results.is_empty(),
        "clear synchronously removes rows"
    );
    let result = settle(&mut feed, "");
    assert!(result.results.is_empty() && result.query_note.is_empty());
    let _ = settle(&mut feed, "");
    assert!(handle.snapshot().results.is_empty());
    Ok(())
}

#[test]
fn displayed_search_results_stay_frozen_until_explicit_requery() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let target = root.path.join("wezterm.exe");
    std::fs::write(&target, "")?;
    let handle = Handle::new();
    let mut live = Live::new(root.clone(), handle.shared.policy.lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    handle.shared.update(|view| view.status = Status::Available);
    let mut feed = QueryFeed::new();
    handle.query("wezterm");
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].relative, "wezterm.exe");

    let (_, lease) = live.ready.clone().unwrap();
    std::fs::remove_file(target)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while lease.current() {
        ensure!(Instant::now() < deadline, "watcher missed deletion");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(reconcile(&mut store, &mut live, || true)?);
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].relative, "wezterm.exe");

    handle.refresh();
    feed.tick(&handle.shared, &store, [&live]);
    assert!(handle.snapshot().results.is_empty());
    Ok(())
}

#[test]
fn snapshot_notifications_coalesce_and_idle_checks_stay_silent() -> Result<()> {
    let handle = Handle::new();
    let mut changes = handle.subscribe();
    assert!(!changes.has_changed()?);
    handle.shared.update_if(|_| false);
    assert!(!changes.has_changed()?);
    handle.query("m");
    handle.query("ma");
    handle.query("main");
    assert!(changes.has_changed()?);
    changes.borrow_and_update();
    assert!(!changes.has_changed()?);
    // An idle completed query has no reason to repaint.
    let cache = tempfile::tempdir()?;
    let store = Store::open(cache.path())?;
    let mut feed = QueryFeed::new();
    handle.query("");
    feed.tick(&handle.shared, &store, []);
    changes.borrow_and_update();
    feed.tick(&handle.shared, &store, []);
    assert!(!changes.has_changed()?);
    Ok(())
}

#[test]
fn cold_query_and_refinement_rank_the_complete_verified_page() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    for n in 0..(MAX_RESULTS + 10) {
        std::fs::write(root.path.join(format!("a-{n:04}-m-a-i-n.txt")), "")?;
    }
    std::fs::create_dir(root.path.join("zzz"))?;
    std::fs::write(root.path.join("zzz/main.txt"), "")?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut progress = SearchProgress::default();
    search_step(&store, [&live], "ma", &mut progress, || true)?;
    for _ in 0..20 {
        if progress.finished {
            break;
        }
        search_step(&store, [&live], "ma", &mut progress, || true)?;
    }
    assert!(progress.finished);
    assert_eq!(progress.hits[0].relative, "zzz/main.txt");
    let previous = progress.hits.len();
    assert_eq!(previous, MAX_RESULTS);
    search_step(&store, [&live], "main", &mut progress, || true)?;
    for _ in 0..20 {
        if progress.finished {
            break;
        }
        search_step(&store, [&live], "main", &mut progress, || true)?;
    }
    assert!(progress.finished);
    assert_eq!(progress.hits[0].relative, "zzz/main.txt");
    assert_eq!(progress.hits.len(), MAX_RESULTS);
    Ok(())
}

#[test]
fn cancelled_scan_does_not_complete_or_consume_all_candidates() -> Result<()> {
    use std::cell::Cell;
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    std::fs::write(root.path.join("a-main.txt"), "")?;
    std::fs::write(root.path.join("zzz-main.txt"), "")?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut progress = SearchProgress::default();
    let checks = Cell::new(0);
    let partial = search_step(&store, [&live], "ma", &mut progress, || {
        checks.set(checks.get() + 1);
        checks.get() <= 2
    })?;
    assert!(partial);
    assert!(!progress.finished);
    assert!(progress.hits.len() < 2);
    Ok(())
}

#[test]
fn productive_global_scan_continues_without_waiting_for_idle_tick() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    std::fs::write(root.path.join("a-m-a-i-n.txt"), "")?;
    std::fs::create_dir(root.path.join("zzz"))?;
    std::fs::write(root.path.join("zzz/main.txt"), "")?;
    let mut store = Store::open(cache.path())?;
    let build = store.start(Scope {
        path: root.path.clone(),
        id: root.identity.clone(),
    })?;
    let real = |relative: &str| -> Leaf {
        Leaf {
            relative: relative.into(),
            kind: EntryKind::File,
            id: fyler_fsops::catalog::current_candidate_identity(
                &root.path,
                relative,
                EntryKind::File,
                true,
            )
            .unwrap(),
            meta: Default::default(),
        }
    };
    store.append(&build, &[real("a-m-a-i-n.txt")])?;
    let count = 8 * CHUNK;
    for batch in (0..count).collect::<Vec<_>>().chunks(CHUNK) {
        let leaves = batch
            .iter()
            .map(|index| Leaf {
                relative: format!("x/{index:06}.bin"),
                kind: EntryKind::File,
                id: root.identity.clone(),
                meta: Default::default(),
            })
            .collect::<Vec<_>>();
        store.append(&build, &leaves)?;
    }
    store.append(&build, &[real("zzz/main.txt")])?;
    let stamp = store.seal(build)?;
    // This synthetic generation represents an immutable, already built
    // index. Start watching after the lengthy fixture population and
    // all candidate identity probes, not before. Real builds reconcile
    // pending events before sealing; this test intentionally bypasses
    // the build path to exercise only the bounded query cursor.
    let mut live = Live::new(root.clone(), Policy::default().lease());
    let watcher = IndexWatch::start(&root, Exclusions::default())?;
    live.ready = Some((stamp, watcher.lease()));
    live.watcher = Some(watcher);
    live.complete = true;
    assert!(live.ready());

    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.query("contains:m");
    feed.tick(&handle.shared, &store, [&live]);
    if !feed.progress.finished {
        assert!(feed.continue_now);
        assert!(handle.snapshot().results.is_empty());
    }
    for _ in 0..128 {
        if feed.progress.finished {
            break;
        }
        assert!(feed.continue_now);
        feed.tick(&handle.shared, &store, [&live]);
    }
    assert!(feed.progress.finished);
    let result = handle.snapshot();
    assert!(!result.searching);
    assert!(
        result
            .results
            .iter()
            .any(|hit| hit.relative == "zzz/main.txt")
    );
    assert_eq!(result.results.len(), 2);

    Ok(())
}

#[test]
fn ranked_search_reaches_better_late_match_and_pages_without_duplicates() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    for n in 0..(MAX_RESULTS + 10) {
        std::fs::write(root.path.join(format!("a-{n:04}-m-a-i-n.txt")), "")?;
    }
    std::fs::create_dir(root.path.join("zzz"))?;
    std::fs::write(root.path.join("zzz/main.txt"), "")?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.query("main");
    for _ in 0..20 {
        feed.tick(&handle.shared, &store, [&live]);
        if feed.progress.finished {
            break;
        }
    }
    let first = handle.snapshot();
    assert_eq!(first.results.len(), MAX_RESULTS);
    assert_eq!(first.results[0].relative, "zzz/main.txt");
    assert!(first.more);
    assert!(handle.current_snapshot(&first));
    assert!(handle.next_page());
    assert!(!handle.current_snapshot(&first));
    for _ in 0..20 {
        feed.tick(&handle.shared, &store, [&live]);
        if feed.progress.finished {
            break;
        }
    }
    let second = handle.snapshot();
    assert_eq!(second.results.len(), 11);
    assert!(
        second
            .results
            .iter()
            .all(|h| first.results.iter().all(|old| h.path() != old.path()))
    );
    handle.query("zzz/main");
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].relative, "zzz/main.txt");
    handle.query(r"zzz\main");
    feed.tick(&handle.shared, &store, [&live]);
    let saved = handle.snapshot();
    assert_eq!(saved.results[0].relative, "zzz/main.txt");
    handle.query("different");
    handle.query(r"zzz\main");
    assert!(
        !handle.current_snapshot(&saved),
        "A→B→A must not revive an old request"
    );
    handle.query(" ");
    feed.tick(&handle.shared, &store, [&live]);
    assert!(handle.snapshot().results.is_empty());
    Ok(())
}

#[test]
fn fuzzy_search_resumes_past_the_first_bounded_slice() -> Result<()> {
    use std::cell::Cell;
    let temp = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let path = temp.path().to_owned();
    let identity = fyler_fsops::catalog::current_root_identity(&path).unwrap();
    for n in 0..310 {
        std::fs::File::create(path.join(format!("a-{n:03}.txt")))?;
    }
    std::fs::File::create(path.join("zzz-last-match.txt"))?;
    let mut live = Live::new(
        IndexRoot {
            path: path.clone(),
            identity,
            volume: None,
        },
        Policy::default().lease(),
    );
    live.watcher = Some(IndexWatch::start(&live.root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut state = SearchProgress::default();
    for round in 0..12 {
        let checks = Cell::new(0);
        let more = search_step(
            &store,
            std::slice::from_ref(&live),
            "contains:last-match",
            &mut state,
            || {
                checks.set(checks.get() + 1);
                checks.get() < 45
            },
        )?;
        if round == 0 {
            assert!(more);
            assert!(state.hits.is_empty());
        }
        if !more {
            break;
        }
    }
    assert_eq!(state.hits.len(), 1);
    assert_eq!(state.hits[0].path(), path.join("zzz-last-match.txt"));
    Ok(())
}
#[test]
fn interrupted_fuzzy_refinements_resume_the_unscanned_snapshot_tail() -> Result<()> {
    use std::cell::Cell;
    let temp = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let path = temp.path().to_owned();
    let identity = fyler_fsops::catalog::current_root_identity(&path).unwrap();
    for n in 0..2400 {
        std::fs::File::create(path.join(format!("a-{n:04}.txt")))?;
    }
    std::fs::File::create(path.join("zzz-abc-last-match.txt"))?;
    let mut live = Live::new(
        IndexRoot {
            path: path.clone(),
            identity,
            volume: None,
        },
        Policy::default().lease(),
    );
    live.watcher = Some(IndexWatch::start(&live.root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut state = SearchProgress::default();
    for query in ["a", "ab", "abc"] {
        let checks = Cell::new(0);
        assert!(search_step(
            &store,
            std::slice::from_ref(&live),
            query,
            &mut state,
            || {
                checks.set(checks.get() + 1);
                checks.get() < 45
            },
        )?);
    }
    for _ in 0..24 {
        if !search_step(
            &store,
            std::slice::from_ref(&live),
            "abc",
            &mut state,
            || true,
        )? {
            break;
        }
    }
    assert!(state.finished);
    assert_eq!(state.hits.len(), 1);
    assert_eq!(state.hits[0].path(), path.join("zzz-abc-last-match.txt"));
    Ok(())
}

#[test]
fn fuzzy_search_folds_greek_sigma_and_unicode_expansions_in_order() {
    for (query, candidate) in [("ΟΣ", "ΟΣ"), ("οσ", "ος"), ("οσ", "ΟΣ"), ("i\u{307}", "İ")]
    {
        assert!(
            NameQuery::parse(query).unwrap().matches(candidate),
            "{query:?} should match {candidate:?}"
        );
    }

    assert!(NameQuery::parse("σxσ").unwrap().matches("Σxς"));
    assert!(!NameQuery::parse("σxσ").unwrap().matches("Σςx"));
    assert!(NameQuery::parse("οΣ").unwrap().matches("οΣ"));
    assert!(!NameQuery::parse("οΣ").unwrap().matches("Ος"));
}
#[test]
fn fuzzy_ties_prefer_shorter_display_paths_then_lexical_paths() {
    let root = IndexRoot {
        path: std::path::PathBuf::from("/work"),
        identity: fyler_core::undo::FileIdentity { volume: 0, file: 0 },
        volume: None,
    };
    let mut progress = SearchProgress {
        parsed: Some(Query::parse("fb").unwrap()),
        roots: vec![root],
        candidates: vec![None],
        direct: vec![
            "long/fb.txt".to_owned(),
            "z/fb.txt".to_owned(),
            "a/fb.txt".to_owned(),
        ],
        ranked: vec![
            RankedHit {
                score: 7,
                root: 0,
                index: 0,
                relative_len: "long/fb.txt".len() as u32,
            },
            RankedHit {
                score: 7,
                root: 0,
                index: 1,
                relative_len: "z/fb.txt".len() as u32,
            },
            RankedHit {
                score: 7,
                root: 0,
                index: 2,
                relative_len: "a/fb.txt".len() as u32,
            },
        ],
        ..SearchProgress::default()
    };
    let page = progress.page(0);
    assert_eq!(
        page.iter()
            .map(|hit| hit.relative.as_str())
            .collect::<Vec<_>>(),
        ["a/fb.txt", "z/fb.txt", "long/fb.txt"]
    );
}
#[test]
fn installation_exclusions_are_exact_automatic_paths_not_data_dirs() -> Result<()> {
    let drive = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    for name in [
        "Windows",
        "Program Files",
        "Program Files (x86)",
        "ProgramData",
        "AppData",
        "work",
    ] {
        std::fs::create_dir(drive.path().join(name))?;
        std::fs::write(drive.path().join(name).join("sample.txt"), "x")?;
    }
    let known = ["Windows"]
        .iter()
        .map(|name| drive.path().join(name))
        .chain([drive.path().to_owned(), other.path().join("Windows")])
        .collect::<Vec<_>>();
    let root = generated_root(drive.path());
    let excluded = default_automatic_exclusions(&root, true, &known);
    assert_eq!(excluded.len(), 1);
    let mut seen = Vec::new();
    index_io::walk(
        &root,
        &Exclusions::new(vec![], true).with_defaults(excluded),
        || true,
        |entry| {
            seen.push(entry.relative);
            Ok(())
        },
    )?;
    seen.sort();
    assert_eq!(
        seen,
        [
            "AppData",
            "AppData/sample.txt",
            "Program Files",
            "Program Files (x86)",
            "Program Files (x86)/sample.txt",
            "Program Files/sample.txt",
            "ProgramData",
            "ProgramData/sample.txt",
            "Windows",
            "work",
            "work/sample.txt"
        ]
    );
    let explicit = generated_root(&drive.path().join("Windows"));
    assert!(default_automatic_exclusions(&explicit, false, &known).is_empty());
    let mut explicit_names = Vec::new();
    index_io::walk(
        &explicit,
        &Exclusions::default(),
        || true,
        |entry| {
            explicit_names.push(entry.relative);
            Ok(())
        },
    )?;
    assert_eq!(explicit_names, ["sample.txt"]);
    assert!(
        default_automatic_exclusions(&generated_root(other.path()), true, &known[..2]).is_empty()
    );
    Ok(())
}

#[test]
fn automatic_exclusions_apply_to_initial_and_changed_subtrees_with_explicit_opt_in() -> Result<()> {
    let drive = tempfile::tempdir()?;
    let profile = drive.path().join("Users/example");
    let local = profile.join("AppData/Local");
    let known = [
        profile.join(".cargo/registry"),
        profile.join(".cargo/git"),
        profile.join(".cache"),
        local.join("Temp"),
    ];
    let generated = [
        profile.join("proj/node_modules"),
        profile.join("proj/__PYCACHE__"),
        profile.join("proj/.git"),
    ];
    let retained = [
        profile.join(".rustup/settings"),
        profile.join(".cargo/config"),
        profile.join(".config"),
        local.join("other"),
        drive.path().join("ProgramData/keep"),
        profile.join("proj/.gitignore"),
        profile.join("proj/node_modules_backup"),
        profile.join("proj/target"),
        profile.join(".rustup/toolchains"),
    ];
    for folder in known.iter().chain(&generated).chain(&retained) {
        std::fs::create_dir_all(folder)?;
        std::fs::write(folder.join("fixture.txt"), "x")?;
    }
    // A Git worktree's .git file is not a directory and must remain visible.
    std::fs::create_dir_all(profile.join("worktree"))?;
    std::fs::write(profile.join("worktree/.git"), "gitdir: ../repo")?;
    let root = generated_root(drive.path());
    let rules = Exclusions::new(vec![], true)
        .with_defaults(default_automatic_exclusions(&root, true, &known));
    let mut indexed = Vec::new();
    index_io::walk(
        &root,
        &rules,
        || true,
        |entry| {
            indexed.push(root.path.join(entry.relative));
            Ok(())
        },
    )?;
    for folder in known.iter().chain(&generated) {
        assert!(
            indexed.contains(folder) && !indexed.contains(&folder.join("fixture.txt")),
            "{folder:?}"
        );
        let relative = folder
            .strip_prefix(&root.path)?
            .to_string_lossy()
            .replace('\\', "/");
        let update = index_io::walk_change(
            &root,
            &relative,
            &rules,
            || true,
            |entry| {
                assert_eq!(entry.relative, relative);
                Ok(())
            },
        )?;
        assert_eq!(update.observed, 1);
        let explicit = generated_root(folder);
        let opted_in = Exclusions::new(
            default_automatic_exclusions(&explicit, false, &known),
            false,
        );
        let mut count = 0;
        index_io::walk(
            &explicit,
            &opted_in,
            || true,
            |_| {
                count += 1;
                Ok(())
            },
        )?;
        assert_eq!(count, 1, "explicit opt-in for {folder:?}");
    }
    for folder in retained {
        assert!(indexed.contains(&folder.join("fixture.txt")), "{folder:?}");
    }
    assert!(indexed.contains(&profile.join("worktree/.git")));
    Ok(())
}

#[cfg(windows)]
#[test]
fn acl_grant_and_revoke_reconcile_without_a_full_rebuild() -> Result<()> {
    use std::process::Command;
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let parent = files.path().join("parent");
    std::fs::create_dir(&parent)?;
    std::fs::write(parent.join("item.txt"), "fixture")?;
    let whoami = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()?;
    ensure!(whoami.status.success(), "Could not resolve fixture user");
    let name = String::from_utf8_lossy(&whoami.stdout);
    let (_, sid) = name
        .trim()
        .rsplit_once(',')
        .context("Missing fixture SID")?;
    let sid = format!("*{}", sid.trim_matches('"'));
    struct RestoreAcl(PathBuf, String);
    impl Drop for RestoreAcl {
        fn drop(&mut self) {
            let _ = Command::new("icacls")
                .arg(&self.0)
                .arg("/remove:d")
                .arg(&self.1)
                .status();
        }
    }
    let _restore = RestoreAcl(parent.clone(), sid.clone());
    let deny = || -> Result<()> {
        ensure!(
            Command::new("icacls")
                .arg(&parent)
                .arg("/deny")
                .arg(format!("{sid}:(RD)"))
                .status()?
                .success(),
            "Fixture ACL deny failed"
        );
        Ok(())
    };
    let allow = || -> Result<()> {
        ensure!(
            Command::new("icacls")
                .arg(&parent)
                .arg("/remove:d")
                .arg(&sid)
                .status()?
                .success(),
            "Fixture ACL restore failed"
        );
        Ok(())
    };
    deny()?;
    let root = generated_root(files.path());
    let rules = Exclusions::default();
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, rules.clone())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &rules,
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let stamp = live.ready.as_ref().context("Missing generation")?.0.clone();
    assert!(store.leaf(&stamp, "parent/item.txt")?.is_none());
    let wait = |live: &mut Live, store: &mut Store, present: bool| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            reconcile(store, live, || true)?;
            if store.leaf(&stamp, "parent/item.txt")?.is_some() == present {
                assert!(live.complete);
                assert!(!live.needs_build(Instant::now() + Duration::from_secs(24 * 60 * 60)));
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "No reconciled security notification"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    allow()?;
    wait(&mut live, &mut store, true)?;
    deny()?;
    wait(&mut live, &mut store, false)?;
    allow()?;
    Ok(())
}

#[test]
fn completed_index_with_skipped_entries_is_not_still_building() {
    assert_eq!(
        index_status(1, 1, 0, true, false, false),
        Status::CompleteWithSkips
    );
    assert_eq!(
        index_status(1, 1, 0, false, false, false),
        Status::Available
    );
    assert_eq!(index_status(0, 1, 0, false, true, false), Status::Building);
    assert_eq!(index_status(0, 1, 0, false, true, true), Status::Degraded);
    assert_eq!(index_status(1, 1, 1, false, false, false), Status::Degraded);
}

#[test]
fn healthy_completed_index_never_rebuilds_just_because_time_passes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let policy = Policy::default();
    let mut live = Live::new(generated_root(root.path()), policy.lease());
    let now = Instant::now();
    assert!(live.needs_build(now));
    live.complete = true;
    assert!(!live.needs_build(now + Duration::from_secs(30 * 60)));
    assert!(!live.needs_build(now + Duration::from_secs(24 * 60 * 60)));
    assert!(!live.needs_build(now + Duration::from_secs(365 * 24 * 60 * 60)));
    // Loss of continuity still requires a rebuild, subject to backoff.
    live.complete = false;
    live.retry_after = now + RETRY;
    assert!(!live.needs_build(now));
    assert!(live.needs_build(now + RETRY));
    Ok(())
}

#[test]
fn blocked_index_retries_only_after_space_recovery_or_explicit_retry() {
    let reserve = 256 * 1024 * 1024;
    let blocked_at = reserve + 10 * 1024 * 1024;
    assert!(!space_recovered(blocked_at, reserve - 1, reserve, true));
    assert!(!space_recovered(
        blocked_at,
        blocked_at + 1024 * 1024,
        reserve,
        false
    ));
    assert!(space_recovered(
        blocked_at,
        blocked_at + 1024 * 1024 + 1,
        reserve,
        false
    ));
    assert!(space_recovered(blocked_at, reserve, reserve, true));
}

#[test]
fn direct_search_returns_partial_results_and_honors_hard_exclusions() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let excluded = root.path.join("private");
    std::fs::create_dir_all(&excluded)?;
    std::fs::write(root.path.join("visible-main.txt"), "")?;
    std::fs::write(excluded.join("hidden-main.txt"), "")?;

    let rules = Exclusions::new(vec![excluded], true);
    let mut store = Store::open(cache.path())?;
    let mut progress = SearchProgress::default();
    assert!(search_step(
        &store,
        [&Live::new(root.clone(), Policy::default().lease())],
        "main",
        &mut progress,
        || true
    )?);
    assert!(
        !progress
            .hits
            .iter()
            .any(|hit| hit.relative.contains("hidden"))
    );

    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.excluded = rules.clone();
    live.watcher = Some(IndexWatch::start(&root, rules.clone())?);
    build(
        &mut store,
        &mut live,
        &rules,
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut complete = SearchProgress::default();
    assert!(!search_step(
        &store,
        [&live],
        "main",
        &mut complete,
        || true
    )?);
    assert_eq!(complete.hits.len(), 1);
    assert_eq!(complete.hits[0].relative, "visible-main.txt");
    Ok(())
}

#[test]
fn displayed_search_results_stay_frozen_across_database_changes_and_generation_switch() -> Result<()>
{
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    std::fs::write(root.path.join("main.txt"), "")?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;

    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.query("main");
    feed.tick(&handle.shared, &store, [&live]);
    let shown = handle.snapshot();
    assert_eq!(shown.results.len(), 1);
    assert_eq!(shown.results[0].relative, "main.txt");
    assert!(!handle.next_page());

    std::fs::write(root.path.join("main-new.txt"), "")?;
    let mut replacement = Live::new(root.clone(), Policy::default().lease());
    replacement.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    build(
        &mut store,
        &mut replacement,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    feed.tick(&handle.shared, &store, [&replacement]);
    assert_eq!(
        handle
            .snapshot()
            .results
            .iter()
            .map(|hit| hit.relative.as_str())
            .collect::<Vec<_>>(),
        ["main.txt"]
    );

    handle.refresh();
    feed.tick(&handle.shared, &store, [&replacement]);
    let refreshed = handle.snapshot();
    assert!(
        refreshed
            .results
            .iter()
            .any(|hit| hit.relative == "main-new.txt")
    );
    Ok(())
}

#[test]
fn closed_search_releases_rows_and_new_search_observes_local_rename_and_current_size() -> Result<()>
{
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let old = root.path.join("before.txt");
    let new = root.path.join("after.txt");
    std::fs::write(&old, "x")?;
    let mut store = Store::open(cache.path())?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let mut handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.shared.update(|view| view.status = Status::Available);
    handle.query("exact:before.txt");
    feed.tick(&handle.shared, &store, [&live]);
    let shown = handle.snapshot();
    assert_eq!(shown.results[0].path(), old);
    handle.control(Control::Resume);
    #[cfg(all(windows, target_env = "msvc"))]
    assert!(
        handle.worker.is_none(),
        "resume before display must not start a desktop scan"
    );
    assert!(handle.current_snapshot(&shown));
    handle.query("");
    feed.tick(&handle.shared, &store, [&live]);
    store.release_memory()?;
    assert!(handle.snapshot().results.is_empty());
    std::fs::rename(&old, &new)?;
    index_io::record_local_changes([old, new.clone()]);
    reconcile(&mut store, &mut live, || true)?;
    std::fs::write(&new, "larger")?;
    handle.query("size:>1B exact:after.txt");
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].path(), new);
    handle.query("exact:before.txt");
    feed.tick(&handle.shared, &store, [&live]);
    assert!(handle.snapshot().results.is_empty());
    Ok(())
}

#[test]
fn refining_after_rename_searches_the_new_snapshot() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let old = root.path.join("zqx-old.txt");
    let new = root.path.join("zqxnew.txt");
    std::fs::write(&old, "")?;
    let mut store = Store::open(cache.path())?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.query("zqx");
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].path(), old);
    std::fs::rename(&old, &new)?;
    index_io::record_local_changes([old.clone(), new.clone()]);
    reconcile(&mut store, &mut live, || true)?;
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].path(), old);
    handle.query("zqxnew");
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results[0].path(), new);
    Ok(())
}

#[test]
fn next_page_session_is_fixed_while_database_changes() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    for i in 0..=MAX_RESULTS {
        std::fs::write(root.path.join(format!("main-{i:04}.txt")), "")?;
    }
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.query("main-");
    feed.tick(&handle.shared, &store, [&live]);
    let first = handle.snapshot();
    assert!(first.more);
    assert_eq!(first.results.len(), MAX_RESULTS);

    let last = (0..=MAX_RESULTS)
        .map(|i| format!("main-{i:04}.txt"))
        .find(|name| first.results.iter().all(|hit| &hit.relative != name))
        .unwrap();
    std::fs::remove_file(root.path.join(&last))?;
    std::fs::write(root.path.join("main-new.txt"), "")?;
    index_io::record_local_changes([root.path.join(&last), root.path.join("main-new.txt")]);
    reconcile(&mut store, &mut live, || true)?;
    assert!(
        store
            .leaf(&live.ready.as_ref().unwrap().0, &last)?
            .is_none()
    );
    let mut next_generation = Live::new(root.clone(), Policy::default().lease());
    next_generation.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    build(
        &mut store,
        &mut next_generation,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    feed.tick(&handle.shared, &store, [&next_generation]);
    assert_eq!(
        handle
            .snapshot()
            .results
            .iter()
            .map(Hit::path)
            .collect::<Vec<_>>(),
        first.results.iter().map(Hit::path).collect::<Vec<_>>()
    );

    assert!(handle.next_page());
    feed.tick(&handle.shared, &store, [&next_generation]);
    let second = handle.snapshot();
    assert_eq!(second.page, 1);
    assert_eq!(second.results.len(), 1);
    assert_eq!(second.results[0].relative, last);
    handle.refresh();
    feed.tick(&handle.shared, &store, [&next_generation]);
    let mut names = handle
        .snapshot()
        .results
        .iter()
        .map(|hit| hit.relative.clone())
        .collect::<Vec<_>>();
    assert!(handle.next_page());
    feed.tick(&handle.shared, &store, [&next_generation]);
    names.extend(
        handle
            .snapshot()
            .results
            .iter()
            .map(|hit| hit.relative.clone()),
    );
    assert!(names.iter().any(|name| name == "main-new.txt"));
    assert!(!names.contains(&last));
    Ok(())
}

#[cfg(windows)]
#[test]
fn explicit_scope_walks_before_build_and_inside_pruned_directories() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let folder = root.path.join("node_modules");
    let private = folder.join("private");
    std::fs::create_dir_all(&private)?;
    std::fs::write(private.join("fixture.txt"), "")?;
    std::fs::write(folder.join("fixture.txt"), "")?;
    let rules = Exclusions::new(vec![private], true);
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.excluded = rules.clone();
    let mut store = Store::open(cache.path())?;
    for built in [false, true] {
        if built {
            live.watcher = Some(IndexWatch::start(&root, rules.clone())?);
            build(
                &mut store,
                &mut live,
                &rules,
                || true,
                || Ok(()),
                |_, _, _| {},
            )?;
        }
        let mut query = SearchProgress::default();
        search_step(
            &store,
            [&live],
            &format!("under:\"{}\" fixture", folder.display()),
            &mut query,
            || true,
        )?;
        assert_eq!(
            query.hits.iter().map(Hit::path).collect::<Vec<_>>(),
            [folder.join("fixture.txt")]
        );
    }
    Ok(())
}

#[test]
fn name_only_attributes_match_indexed_names_after_files_disappear() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let rust = root.path.join("synthetic.rs");
    let folder = root.path.join("synthetic-dir");
    std::fs::write(&rust, "")?;
    std::fs::create_dir(&folder)?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    // Isolate the published snapshot from asynchronous deletion notifications.
    let watch_dir = tempfile::tempdir()?;
    live.watcher = Some(IndexWatch::start(
        &generated_root(watch_dir.path()),
        Exclusions::default(),
    )?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    std::fs::remove_file(&rust)?;
    std::fs::remove_dir(&folder)?;

    for query in [
        "ext:rs synthetic",
        "kind:file synthetic",
        "type:dir synthetic",
    ] {
        let mut progress = SearchProgress::default();
        search_step(&store, [&live], query, &mut progress, || true)?;
        assert_eq!(progress.hits.len(), 1, "{query}");
        let expected = if query.starts_with("type:") {
            "synthetic-dir"
        } else {
            "synthetic.rs"
        };
        assert_eq!(progress.hits[0].relative, expected, "{query}");
    }
    Ok(())
}

#[test]
fn extension_filter_refinement_from_r_to_rs_finds_indexed_candidates() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    std::fs::write(root.path.join("module.rs"), "")?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let mut store = Store::open(cache.path())?;
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;

    let mut progress = SearchProgress::default();
    search_step(&store, [&live], "ext:r", &mut progress, || true)?;
    assert!(progress.hits.is_empty());
    search_step(&store, [&live], "ext:rs", &mut progress, || true)?;
    assert_eq!(progress.hits.len(), 1);
    assert_eq!(progress.hits[0].relative, "module.rs");
    Ok(())
}

#[cfg(windows)]
#[test]
fn scoped_search_refresh_reuses_feed_after_local_changes() -> Result<()> {
    let files = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let root = generated_root(files.path());
    let folder = root.path.join("scope");
    std::fs::create_dir(&folder)?;
    std::fs::write(folder.join("fixture-old.txt"), "")?;
    let mut live = Live::new(root.clone(), Policy::default().lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let store = Store::open(cache.path())?;
    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    let query = format!("under:\"{}\" fixture", folder.display());
    handle.query(&query);
    feed.tick(&handle.shared, &store, [&live]);
    assert_eq!(handle.snapshot().results.len(), 1);
    assert_eq!(
        handle.snapshot().results[0].relative,
        "scope/fixture-old.txt"
    );

    let old = folder.join("fixture-old.txt");
    let new = folder.join("fixture-new.txt");
    std::fs::rename(&old, &new)?;
    index_io::record_local_changes([old, new]);
    handle.refresh();
    feed.tick(&handle.shared, &store, [&live]);
    let refreshed = handle.snapshot();
    assert_eq!(refreshed.results.len(), 1);
    assert_eq!(refreshed.results[0].relative, "scope/fixture-new.txt");
    Ok(())
}
