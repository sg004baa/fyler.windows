use super::*;
mod restart;
use std::cell::Cell;

impl QueryFeed {
    fn run_pending<'a>(
        &mut self,
        shared: &Arc<Shared>,
        store: &Store,
        lives: impl Iterator<Item = &'a Live> + Clone,
    ) -> Result<()> {
        let previous = self.serial;
        if shared.warm_requested.swap(false, Ordering::AcqRel) {
            for live in lives.clone() {
                if shared.requests.load(Ordering::Acquire) != previous
                    || matches!(shared.mode(), Control::Pause | Control::Disable)
                {
                    break;
                }
                if let Some((stamp, lease)) = &live.ready
                    && lease.healthy()
                    && live.identity_current()
                {
                    store.candidates(stamp)?;
                }
            }
        }
        loop {
            self.tick(shared, store, lives.clone());
            if !self.continue_now
                || shared.requests.load(Ordering::Acquire) != self.serial
                || Arc::strong_count(shared) == 1
                || shared.page.load(Ordering::Acquire) != self.page
                || matches!(shared.mode(), Control::Pause | Control::Disable)
            {
                break;
            }
            std::thread::yield_now();
        }
        Ok(())
    }
}

#[cfg(all(windows, target_env = "msvc"))]
pub(super) fn run_windows(weak: &std::sync::Weak<Shared>) -> Result<()> {
    let _background = index_io::Background::begin()
        .context(IndexStartup("Could not set background indexing priority."))?;
    let _power = index_io::PowerNotifications::register().context(IndexStartup(
        "Could not register sleep/resume notifications for the filename index.",
    ))?;
    let mut revision = index_io::revision();
    let base = fyler_fsops::known_folders::local_app_data().context(IndexStartup(
        "Could not locate local profile storage for the filename index.",
    ))?;
    let cache = fyler_fsops::index_cache::prepare(&base).context(IndexStartup(
        "Could not verify private local storage for the filename index.",
    ))?;
    let mut diagnostics = diagnostics::IndexDiagnostics::open(&cache);
    diagnostics.record(format_args!("worker started"));
    let disabled = cache.join("disabled");
    let available = index_io::local_cache_available(&cache).context(IndexStartup(
        "Could not verify free disk space for the filename index (256 MiB minimum).",
    ))?;
    if available < FREE_RESERVE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "filename-index reserve unavailable",
        )
        .into());
    }
    let mut store = Store::open(&cache).context(IndexStartup(
        "Could not open the filename index database or its privacy settings.",
    ))?;
    let space = store
        .configure_space(available, FREE_RESERVE)
        .context(IndexStartup(
            "Could not configure filename index disk space.",
        ))?;
    log_space(
        &mut diagnostics,
        "startup",
        "configured",
        Some(available),
        Ok(space),
    );
    let last_free = Cell::new(available);
    let capacity = || -> Result<()> {
        let available = index_io::local_cache_available(&cache)?;
        if available < FREE_RESERVE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "filename-index reserve unavailable",
            )
            .into());
        }
        last_free.set(available);
        Ok(())
    };

    let mut blocked_free = None::<u64>;
    let mut next_space_check = Instant::now();
    let mut last_resume = 0;
    let mut scopes = Vec::<Live>::new();
    let mut missing_registered = 0;
    let mut previous_discovery = None;
    let default_dirs = fyler_fsops::known_folders::index_default_dirs();

    let mut control = None;
    let mut feed = QueryFeed::new();
    let mut next_source_poll = Instant::now();
    let mut next_cleanup = Instant::now();
    let mut rules = store.exclusions().context(IndexStartup(
        "Could not load the filename index exclusion settings.",
    ))?;
    if let Some(shared) = weak.upgrade() {
        shared.update(|view| view.exclusions = rules.iter().map(|r| r.path.clone()).collect());
    }
    while let Some(shared) = weak.upgrade() {
        let resume = shared.resume_requests.load(Ordering::Acquire);
        if let Some(previous_free) = blocked_free
            && (resume != last_resume || Instant::now() >= next_space_check)
        {
            let free = index_io::local_cache_available(&cache)?;
            if space_recovered(previous_free, free, FREE_RESERVE, resume != last_resume) {
                match store.configure_space(free, FREE_RESERVE) {
                    Ok(space) => {
                        log_space(
                            &mut diagnostics,
                            "recovery",
                            "space recovered",
                            Some(free),
                            Ok(space),
                        );
                        blocked_free = None;
                        shared.update(|view| view.action_note = "");
                        next_source_poll = Instant::now();
                    }
                    Err(error) => {
                        log_space(
                            &mut diagnostics,
                            "recovery",
                            "configure failed",
                            Some(free),
                            store.space(),
                        );
                        diagnostics.record(format_args!(
                            "space recovery configuration failed: {error:#}"
                        ));
                    }
                }
            }
            next_space_check = Instant::now() + RETRY;
        }
        let manual_retry = resume != last_resume;
        last_resume = resume;
        let actual = index_io::revision();
        if revision != actual {
            revision = actual;
            scopes.clear();
            shared.update(|view| {
                view.roots_ready = 0;
                view.status = Status::Building;
                view.action_note = "Storage changed or Windows resumed; verifying current scopes";
            });
            next_source_poll = Instant::now();
        }
        let prune = shared.exclusion.lock().expect("index exclusion").take();
        if let Some(command) = prune {
            // Authenticate against the admitted roots that prompted this edit
            // before clearing them. Even failures retire the preceding result
            // generation; no pre-edit hit can enter a new preview callback.
            let path =
                index_io::explicit_path(&command.path).context("Invalid exclusion request")?;
            let result = if command.remove {
                store.include(&path)
            } else {
                let roots = scopes.iter().map(|s| s.root.clone()).collect::<Vec<_>>();
                Rule::admit(path, &roots).and_then(|rule| {
                    store.exclude(&rule)?;
                    Ok(true)
                })
            };
            rules = store.exclusions()?;
            scopes.clear();
            shared.update(|view| {
                view.exclusions = rules.iter().map(|r| r.path.clone()).collect();
                view.results = Arc::from([]);
                view.action_note = match result {
                    Ok(true) if command.remove => {
                        "Exclusion removed; current scopes will be rebuilt"
                    }
                    Ok(true) => "Exclusion saved; current scopes will be rebuilt",
                    Ok(false) => "No saved exclusion matched that path",
                    Err(_) => {
                        "Exclusion not changed; use an ordinary file or folder in a live scope"
                    }
                };
            });
            next_source_poll = Instant::now();
            shared.restart_feed(&mut feed);
        }

        let enrollment = shared.enrollment.lock().expect("index enrollment").take();
        if let Some(command) = enrollment {
            let result = if command.remove {
                store.unregister(&command.path)
            } else {
                index_io::explicit_root(&command.path).and_then(|root| {
                    if root.path.ancestors().any(|p| p == cache) {
                        anyhow::bail!("The index cannot index its own storage");
                    }
                    store.register(&root)?;
                    Ok(true)
                })
            };
            shared.update(|view| {
                view.action_note = match result {
                    Ok(true) if command.remove => "Explicit scope removed from the index",
                    Ok(true) => "Explicit scope registered",
                    Ok(false) => "No exact registration matched that path",
                    Err(_) => "Scope unavailable or not admitted",
                };
                view.results = Arc::from([]);
            });
            next_source_poll = Instant::now();
            scopes.clear();
            shared.restart_feed(&mut feed);
        }
        let mode = shared.mode();
        if control != Some(mode)
            || (mode == Control::Resume && manual_retry && blocked_free.is_none())
        {
            if mode == Control::Resume && manual_retry && blocked_free.is_none() {
                for scope in &mut scopes {
                    scope.request_rebuild();
                }
            }
            control = Some(mode);
            next_source_poll = Instant::now();
            if matches!(mode, Control::Pause | Control::Disable) {
                scopes.clear();
                shared.restart_feed(&mut feed);
                store.release_memory()?;
            }
            match mode {
                Control::Disable => {
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&disabled)
                    {
                        Ok(_) => (),
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
                        Err(_) => shared.update(|view| {
                            view.query_note =
                                "Disabled this session only: could not save preference"
                        }),
                    }
                }
                Control::Resume => match std::fs::symlink_metadata(&disabled) {
                    Ok(_) if index_io::single_cache_file(&disabled)? => {
                        std::fs::remove_file(&disabled)?;
                    }
                    Ok(_) => anyhow::bail!("Invalid filename-index preference marker"),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                    Err(err) => return Err(err.into()),
                },
                _ => (),
            }
            if matches!(mode, Control::Pause | Control::Disable) {
                shared.update(|view| {
                    view.results = Arc::from([]);
                    view.roots_ready = 0;
                    view.roots_total = 0;
                });
            }
        }
        let disabled_on_disk =
            mode == Control::Auto && std::fs::symlink_metadata(&disabled).is_ok();
        if disabled_on_disk || matches!(mode, Control::Pause | Control::Disable) {
            shared.update_if(|view| {
                let previous = view.status;
                view.status = if mode == Control::Pause {
                    Status::Paused
                } else {
                    Status::Disabled
                };
                view.status != previous
            });
            drop(shared);
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        if Instant::now() >= next_source_poll {
            let automatic_roots = index_io::fixed_roots();
            let mut seen = automatic_roots.clone();
            let admitted = store.registrations()?;
            let discovery = (automatic_roots.clone(), admitted.clone());
            if previous_discovery.as_ref() != Some(&discovery) {
                diagnostics.record(format_args!(
                    "discovery: fixed_roots={} registered_roots={}",
                    seen.len(),
                    admitted.len()
                ));
                previous_discovery = Some(discovery);
            }
            let mut missing = 0;
            for root in &admitted {
                if !root.current() {
                    missing += 1;
                    continue;
                }
                if !seen.contains(root) {
                    seen.push(root.clone());
                }
            }
            seen.retain(|root| {
                !rules
                    .iter()
                    .any(|r| r.overlaps(root) && index_io::within_path(&root.path, &r.path))
            });
            missing_registered = missing;
            scopes.retain(|scope| {
                seen.contains(&scope.root)
                    && scope.automatic == automatic_roots.contains(&scope.root)
            });
            let first_new = scopes.len();
            for root in seen {
                if !scopes.iter().any(|s| s.root == root) {
                    let mut scope = Live::new(root, shared.policy.lease());
                    scope.automatic = automatic_roots.contains(&scope.root);
                    scopes.push(scope);
                }
            }
            for scope in &mut scopes {
                scope.registered = admitted.contains(&scope.root);
                let mut hard_paths = vec![cache.clone()];
                hard_paths.extend(
                    rules
                        .iter()
                        .filter(|rule| rule.overlaps(&scope.root))
                        .map(|rule| rule.path.clone()),
                );
                scope.excluded = Exclusions::new(hard_paths, true).with_defaults(
                    default_automatic_exclusions(&scope.root, true, &default_dirs),
                );
            }
            if !manual_retry && blocked_free.is_none() {
                for scope in &mut scopes[first_new..] {
                    match restart::resume(&mut store, scope, || {
                        weak.strong_count() > 1
                            && !matches!(shared.mode(), Control::Pause | Control::Disable)
                            && shared.exclusion.lock().expect("index exclusion").is_none()
                    }) {
                        Ok(true) => diagnostics.record(format_args!("sealed generation resumed")),
                        Ok(false) => (),
                        Err(error) => diagnostics.record(format_args!(
                            "sealed generation resume failed; rebuilding: {error:#}"
                        )),
                    }
                }
            }
            next_source_poll = Instant::now() + RETRY;
        }
        let query_pending = shared.requests.load(Ordering::Acquire) != feed.serial
            || shared.page.load(Ordering::Acquire) != feed.page;
        let pending_query = query_pending
            .then(|| shared.query.lock().expect("index query").clone())
            .and_then(|text| Query::parse(&text).ok());
        for live in &mut scopes {
            let relevant = pending_query
                .as_ref()
                .is_none_or(|query| query.includes_root(&live.root.path, live.registered));
            if relevant && live.complete && blocked_free.is_none() && !live.ready() {
                match capacity().and_then(|()| {
                    reconcile(&mut store, live, || {
                        weak.strong_count() > 1
                            && !matches!(shared.mode(), Control::Pause | Control::Disable)
                            && shared.exclusion.lock().expect("index exclusion").is_none()
                    })
                }) {
                    Ok(_) => {}
                    Err(error) if space_failure(&error) => {
                        let free = index_io::local_cache_available(&cache)?;
                        log_space(
                            &mut diagnostics,
                            "reconcile",
                            "disk full",
                            Some(free),
                            store.space(),
                        );
                        diagnostics.record(format_args!("reconcile paused: {error:#}"));
                        blocked_free = Some(free);
                        next_space_check = Instant::now() + RETRY;
                        live.ready = None;
                        live.complete = false;
                        live.watcher = None;
                        live.request_rebuild();
                    }
                    Err(error) => {
                        diagnostics.record(format_args!("reconcile failed: {error:#}"));
                        live.ready = None;
                        live.complete = false;
                        live.watcher = None;
                        live.request_rebuild();
                    }
                }
            }
        }
        let ready = scopes
            .iter()
            .filter(|s| {
                s.identity_current()
                    && s.complete
                    && s.ready.as_ref().is_some_and(|(_, lease)| {
                        lease.healthy() && (blocked_free.is_none() || lease.current())
                    })
            })
            .count();
        let now = Instant::now();
        let next = scopes.iter().position(|s| s.needs_build(now));
        let build_allowed = shared.build_allowed.load(Ordering::Acquire);
        shared.update_if(|view| {
            let before = (view.status, view.action_note);
            view.roots_ready = ready;
            view.roots_total = scopes.len() + missing_registered;
            view.status = if !build_allowed && next.is_some() && blocked_free.is_none() {
                Status::Waiting
            } else {
                index_status(
                    ready,
                    scopes.len(),
                    missing_registered,
                    scopes.iter().any(|s| s.inaccessible != 0),
                    next.is_some(),
                    blocked_free.is_some(),
                )
            };
            if blocked_free.is_some() {
                view.action_note = "Index paused until free disk space recovers or Ctrl+R retries";
            }
            before != (view.status, view.action_note)
        });
        // Don't freeze an empty first page before the first build batch.
        let awaiting_batch = ready == 0 && next.is_some() && blocked_free.is_none();
        if !awaiting_batch || {
            let text = shared.query.lock().expect("index query");
            text.trim().is_empty() || Query::parse(&text).is_ok_and(|q| q.folder().is_some())
        } {
            feed.run_pending(&shared, &store, scopes.iter())?;
        }
        if !build_allowed {
            drop(shared);
            std::thread::park_timeout(Duration::from_millis(100));
            continue;
        }
        // Retire stale generations even when no new build is due. Otherwise a
        // completed replacement keeps the previous full-volume copy until
        // the next scan. One bounded deletion per turn keeps input responsive.
        if blocked_free.is_none() && (next.is_some() || Instant::now() >= next_cleanup) {
            let free = index_io::local_cache_available(&cache)?;
            if free < FREE_RESERVE {
                log_space(
                    &mut diagnostics,
                    "cleanup",
                    "low space",
                    Some(free),
                    store.space(),
                );
                blocked_free = Some(free);
                next_space_check = Instant::now() + RETRY;
                continue;
            }
            let keep = scopes
                .iter()
                .filter_map(|s| s.ready.as_ref().map(|(stamp, _)| stamp))
                .chain(feed.progress.cursor.iter().map(|cursor| &cursor.stamp))
                .collect::<Vec<_>>();
            match store.trim_one(&keep) {
                Ok(true) => {
                    next_cleanup = Instant::now();
                    std::thread::park_timeout(Duration::from_millis(2));
                    continue;
                }
                Ok(false) => {
                    next_cleanup = Instant::now() + RETRY;
                    let idle_query = feed.progress.text.trim().is_empty() && !feed.continue_now;
                    if next.is_none() && !query_pending && idle_query {
                        match store.merge_one(&keep) {
                            Ok(_) => (),
                            Err(error) if space_failure(&error) => {
                                let free = index_io::local_cache_available(&cache)?;
                                log_space(
                                    &mut diagnostics,
                                    "merge",
                                    "disk full",
                                    Some(free),
                                    store.space(),
                                );
                                diagnostics
                                    .record(format_args!("generation merge paused: {error:#}"));
                                blocked_free = Some(free);
                                next_space_check = Instant::now() + RETRY;
                            }
                            Err(error) => diagnostics
                                .record(format_args!("generation merge failed: {error:#}")),
                        }
                    }
                }
                Err(error) if space_failure(&error) => {
                    let free = index_io::local_cache_available(&cache)?;
                    log_space(
                        &mut diagnostics,
                        "cleanup",
                        "disk full",
                        Some(free),
                        store.space(),
                    );
                    blocked_free = Some(free);
                    next_space_check = Instant::now() + RETRY;
                    continue;
                }
                Err(error) => return Err(error),
            }
            // Startup's discarded generations have no live reader. Compact the
            // empty disposable candidate database before building it again;
            // never VACUUM live candidates or the policy database.
            if next.is_some()
                && keep.is_empty()
                && let Err(error) = store.compact_empty_candidates()
            {
                diagnostics.record(format_args!(
                    "empty candidate compaction skipped: {error:#}"
                ));
            }
        }
        if let Some(i) = next.filter(|_| blocked_free.is_none()) {
            let free = index_io::local_cache_available(&cache)?;
            if free < FREE_RESERVE {
                log_space(
                    &mut diagnostics,
                    "preflight",
                    "low space",
                    Some(free),
                    store.space(),
                );
                blocked_free = Some(free);
                next_space_check = Instant::now() + RETRY;
                continue;
            }
            let space = match store.configure_space(free, FREE_RESERVE) {
                Ok(space) => space,
                Err(error) if space_failure(&error) => {
                    log_space(
                        &mut diagnostics,
                        "build",
                        "reserve/configuration failure",
                        Some(free),
                        store.space(),
                    );
                    diagnostics.record(format_args!("build space configuration failed: {error:#}"));
                    blocked_free = Some(free);
                    next_space_check = Instant::now() + RETRY;
                    drop(shared);
                    continue;
                }
                Err(error) => return Err(error),
            };
            log_space(
                &mut diagnostics,
                "build",
                "configured",
                Some(free),
                Ok(space),
            );
            let (before, after) = scopes.split_at_mut(i);
            let (live, after) = after.split_first_mut().expect("valid scope slot");
            live.retry_after = Instant::now() + RETRY;
            let excluded = live.excluded.clone();
            diagnostics.record(format_args!(
                "build started: scope={i} registered={}",
                live.registered
            ));
            let started = Instant::now();
            let mut scanned = 0_u64;
            let mut replacement = Live::new(live.root.clone(), live.policy.clone());
            replacement.registered = live.registered;
            replacement.automatic = live.automatic;
            replacement.excluded = excluded.clone();
            replacement.watcher = match IndexWatch::start(&live.root, excluded.clone()) {
                Ok(watcher) => Some(watcher),
                Err(error) => {
                    diagnostics.record(format_args!("watcher start failed: {error:#}"));
                    None
                }
            };
            let checkpoint = match &replacement.watcher {
                Some(_) => match index_io::journal::checkpoint(&replacement.root) {
                    Ok(cursor) => Some(cursor),
                    Err(error) => {
                        diagnostics
                            .record(format_args!("journal checkpoint unavailable: {error:#}"));
                        None
                    }
                },
                None => None,
            };
            let pace_failed = std::sync::atomic::AtomicBool::new(false);
            let allowed = || {
                weak.strong_count() > 1
                    && !matches!(shared.mode(), Control::Pause | Control::Disable)
                    && shared
                        .enrollment
                        .lock()
                        .expect("index enrollment")
                        .is_none()
                    && !pace_failed.load(Ordering::Acquire)
            };
            let mut build_load = index_io::BuildLoad::new();
            let mut pace_error = None;
            let outcome = build(
                &mut store,
                &mut replacement,
                &excluded,
                allowed,
                capacity,
                |db, n, current| {
                    scanned += n as u64;
                    shared.snapshot.lock().expect("index snapshot").scanned += n as u64;
                    let pending_query = shared.requests.load(Ordering::Acquire) != feed.serial
                        || shared.page.load(Ordering::Acquire) != feed.page;
                    if pending_query {
                        let permit = || {
                            weak.strong_count() > 1
                                && !matches!(shared.mode(), Control::Pause | Control::Disable)
                                && shared.exclusion.lock().expect("index exclusion").is_none()
                        };
                        for candidate in before
                            .iter_mut()
                            .chain(std::iter::once(&mut *live))
                            .chain(after.iter_mut())
                        {
                            if candidate.complete
                                && let Err(error) = reconcile(db, candidate, permit)
                            {
                                diagnostics.record(format_args!(
                                    "reconcile during build failed: {error:#}"
                                ));
                                candidate.ready = None;
                                candidate.complete = false;
                                candidate.watcher = None;
                                candidate.request_rebuild();
                            }
                        }
                    }
                    if let Err(error) = feed.run_pending(
                        &shared,
                        db,
                        before
                            .iter()
                            .chain(std::iter::once(if live.ready() { &*live } else { current }))
                            .chain(after.iter()),
                    ) {
                        pace_failed.store(true, Ordering::Release);
                        pace_error = Some(error);
                        return;
                    }
                    if let Err(error) =
                        build_load.after_batch(pending_query || feed.continue_now, last_free.get())
                    {
                        diagnostics.record(format_args!("build load sample failed: {error:#}"));
                        pace_failed.store(true, Ordering::Release);
                        pace_error = Some(error);
                    }
                },
            );
            if let Some(error) = pace_error {
                return Err(error);
            }
            match &outcome {
                Ok(()) => diagnostics.record(format_args!(
                    "build completed: scope={i} elapsed_ms={} parked_ms={} scanned={scanned} inaccessible={}",
                    started.elapsed().as_millis(),
                    build_load.parked_duration().as_millis(),
                    replacement.inaccessible
                )),
                Err(error) => diagnostics.record(format_args!(
                    "build failed: scope={i} elapsed_ms={} parked_ms={} scanned={scanned} error={error:#}",
                    started.elapsed().as_millis(),
                    build_load.parked_duration().as_millis()
                )),
            }
            if outcome.is_ok()
                && let Some(cursor) = checkpoint
                && let Err(error) = restart::save_build_checkpoint(&mut store, &replacement, cursor)
            {
                diagnostics.record(format_args!("journal checkpoint save failed: {error:#}"));
            }
            if outcome.is_ok() {
                *live = replacement;
            }
            next_cleanup = Instant::now();
            live.retry_after = Instant::now()
                + if outcome.is_ok() {
                    RETRY
                } else {
                    Duration::from_secs(75)
                };
            if let Err(error) = outcome
                && space_failure(&error)
            {
                let free = index_io::local_cache_available(&cache)?;
                log_space(
                    &mut diagnostics,
                    "failure",
                    "disk full or reserve",
                    Some(free),
                    store.space(),
                );
                blocked_free = Some(free);
                live.retry_after = Instant::now();
                next_space_check = Instant::now() + RETRY;
            }
        }
        drop(shared);
        if feed.continue_now {
            // A productive query is already bounded by its time/page slice.
            // Let other threads run without inserting another fixed idle gap.
            std::thread::yield_now();
        } else {
            std::thread::park_timeout(Duration::from_millis(100));
        }
    }
    Ok(())
}
