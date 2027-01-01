use super::*;
use std::path::{Path, PathBuf};

const REAL_FILES: usize = 1_024;
const SYNTHETIC_FILES: usize = 50_000;
const BENCH_POLICY: &[u8] = b"fyler-storage-bench-v1";

/// Run with `cargo test -p fyler-app --bin fyler --features sqlite-index-prototype
/// --release global_index::bench_storage::compare_storage -- --ignored --exact
/// --nocapture`. Set FYLER_INDEX_BENCH_ROOT to the same stable dedicated absolute
/// path for both revisions. Use a fresh empty FYLER_INDEX_BENCH_CACHE for every
/// build run. Then run compare_reopen separately in a fresh process with the same
/// persistent root and cache to measure private memory while loading the fixture.
#[test]
#[ignore = "opt-in release/native-storage comparison"]
fn compare_storage() -> Result<()> {
    let root_path = required_path("FYLER_INDEX_BENCH_ROOT")?;
    let cache_path = required_path("FYLER_INDEX_BENCH_CACHE")?;
    std::fs::create_dir_all(&root_path)?;
    std::fs::create_dir_all(&cache_path)?;
    ensure!(
        std::fs::read_dir(&cache_path)?
            .next()
            .transpose()?
            .is_none(),
        "FYLER_INDEX_BENCH_CACHE must be empty; use a fresh dedicated cache directory"
    );

    let real_root_path = root_path.join("real-1024");
    std::fs::create_dir_all(&real_root_path)?;
    seed_real_fixture(&real_root_path)?;
    let root = bench_index_root(&real_root_path)?;

    let walk_started = Instant::now();
    let mut walked_files = 0usize;
    let report = index_io::walk(
        &root,
        &Exclusions::default(),
        || true,
        |entry| {
            if entry.kind == EntryKind::File {
                walked_files += 1;
            }
            Ok(())
        },
    )?;
    let walk_us = walk_started.elapsed().as_micros();
    ensure!(
        walked_files == REAL_FILES,
        "walk file count mismatch: {walked_files}"
    );
    let indexed_entries = REAL_FILES + REAL_FILES / 64;

    let real_cache = cache_path.join("real");
    std::fs::create_dir_all(&real_cache)?;
    let mut store = Store::open(&real_cache)?;
    let policy = Policy::default();
    let mut live = Live::new(root.clone(), policy.lease());
    live.watcher = Some(IndexWatch::start(&root, Exclusions::default())?);
    let build_started = Instant::now();
    build(
        &mut store,
        &mut live,
        &Exclusions::default(),
        || true,
        || Ok(()),
        |_, _, _| {},
    )?;
    let build_us = build_started.elapsed().as_micros();
    let real_stamp = live
        .ready
        .as_ref()
        .context("real build not published")?
        .0
        .clone();
    ensure!(
        store.candidates(&real_stamp)?.len() == indexed_entries,
        "real index count mismatch"
    );
    let real_disk_bytes = directory_bytes(&real_cache)?;

    let handle = Handle::new();
    let mut feed = QueryFeed::new();
    handle.query("c");
    drive_query(&handle, &mut feed, &store, &live, "c")?;
    handle.query("common-report");
    let (first_page_us, final_page_us, fingerprint, result_count) =
        drive_query(&handle, &mut feed, &store, &live, "common-report")?;
    let (next_first_us, next_final_us, next_fingerprint, next_count) =
        drive_next_page(&handle, &mut feed, &store, &live, "common-report")?;
    println!(
        "{{\"case\":\"real\",\"files\":{walked_files},\"indexed_entries\":{indexed_entries},\"walk_us\":{walk_us},\"inaccessible\":{},\"build_us\":{build_us},\"disk_bytes\":{real_disk_bytes},\"first_page_us\":{first_page_us},\"final_page_us\":{final_page_us},\"result_count\":{result_count},\"fingerprint\":\"{fingerprint:016x}\",\"next_page_first_us\":{next_first_us},\"next_page_final_us\":{next_final_us},\"next_page_count\":{next_count},\"next_page_fingerprint\":\"{next_fingerprint:016x}\"}}",
        report.inaccessible
    );
    drop(live);
    drop(store);

    let synthetic_root_path = root_path.join("synthetic-scope");
    std::fs::create_dir_all(&synthetic_root_path)?;
    let synthetic_scope = Scope {
        path: synthetic_root_path.clone(),
        id: fyler_fsops::catalog::current_root_identity(&synthetic_root_path)
            .context("synthetic root identity unavailable")?,
    };
    let synthetic_cache = cache_path.join("synthetic");
    std::fs::create_dir_all(&synthetic_cache)?;
    let mut synthetic_store = Store::open(&synthetic_cache)?;
    let append_started = Instant::now();
    let build = synthetic_store.start(synthetic_scope.clone())?;
    let mut batch = Vec::with_capacity(CHUNK);
    for i in 0..SYNTHETIC_FILES {
        let group = i / 1_000;
        batch.push(Leaf {
            relative: format!("nested/group-{group:02}/repeated-name-{:05}.txt", i % 1_000),
            kind: EntryKind::File,
            id: fyler_core::undo::FileIdentity {
                volume: synthetic_scope.id.volume,
                file: u128::try_from(i + 1)?,
            },
            meta: fyler_core::fileinfo::EntryMeta {
                size: Some((i % 97 + 1) as u64),
                ..fyler_core::fileinfo::EntryMeta::default()
            },
        });
        if batch.len() == CHUNK {
            synthetic_store.append(&build, &batch)?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        synthetic_store.append(&build, &batch)?;
    }
    let synthetic_stamp = synthetic_store.seal(build)?;
    let append_seal_us = append_started.elapsed().as_micros();
    ensure!(
        synthetic_store.candidates(&synthetic_stamp)?.len() == SYNTHETIC_FILES,
        "synthetic index count mismatch"
    );
    synthetic_store.checkpoint(&synthetic_stamp, BENCH_POLICY, 7, SYNTHETIC_FILES as i64, 0)?;
    let synthetic_disk_bytes = directory_bytes(&synthetic_cache)?;
    println!(
        "{{\"case\":\"synthetic_build\",\"files\":{SYNTHETIC_FILES},\"append_seal_us\":{append_seal_us},\"disk_bytes\":{synthetic_disk_bytes}}}"
    );
    Ok(())
}

/// Run in a fresh process after compare_storage, preserving its fixture and cache.
#[test]
#[ignore = "opt-in clean-process reopen memory comparison"]
fn compare_reopen() -> Result<()> {
    let root_path = required_path("FYLER_INDEX_BENCH_ROOT")?;
    let cache_path = required_path("FYLER_INDEX_BENCH_CACHE")?;
    let synthetic_root_path = root_path.join("synthetic-scope");
    let synthetic_scope = Scope {
        path: synthetic_root_path.clone(),
        id: fyler_fsops::catalog::current_root_identity(&synthetic_root_path)
            .context("synthetic root identity unavailable")?,
    };
    let synthetic_cache = cache_path.join("synthetic");

    let memory_before = memory_counters()?;
    let reopen_started = Instant::now();
    let reopened = Store::open(&synthetic_cache)?;
    let (resumed, journal, next, inaccessible) = reopened
        .resume(&synthetic_scope, BENCH_POLICY)?
        .context("synthetic checkpoint did not resume")?;
    let loaded = reopened.candidates(&resumed)?;
    let resume_load_us = reopen_started.elapsed().as_micros();
    ensure!(
        journal == 7 && next == SYNTHETIC_FILES as i64 && inaccessible == 0,
        "resumed checkpoint differs"
    );
    ensure!(
        loaded.len() == SYNTHETIC_FILES,
        "reopened index count mismatch"
    );

    let synthetic_root = bench_index_root(&synthetic_scope.path)?;
    let mut synthetic_live = Live::new(synthetic_root.clone(), Policy::default().lease());
    synthetic_live.watcher = Some(IndexWatch::start(&synthetic_root, Exclusions::default())?);
    synthetic_live.ready = Some((resumed, synthetic_live.watcher.as_ref().unwrap().lease()));
    synthetic_live.complete = true;
    let query_handle = Handle::new();
    let mut feed = QueryFeed::new();
    query_handle.query("r");
    let loaded_private = memory_counters()?
        .private
        .saturating_sub(memory_before.private);
    let (first_us, final_us, fingerprint, count) =
        drive_query(&query_handle, &mut feed, &reopened, &synthetic_live, "r")?;
    println!(
        "{{\"case\":\"first\",\"loaded_private\":{loaded_private},\"first_us\":{first_us},\"final_us\":{final_us},\"fingerprint\":\"{fingerprint:016x}\",\"count\":{count}}}"
    );
    query_handle.query("r9");
    let (rank_first_us, rank_final_us, rank_fingerprint, rank_count) =
        drive_query(&query_handle, &mut feed, &reopened, &synthetic_live, "r9")?;
    let (next_first_us, next_final_us, next_fingerprint, next_count) =
        drive_next_page(&query_handle, &mut feed, &reopened, &synthetic_live, "r9")?;
    let memory_after = memory_counters()?;
    println!(
        "{{\"case\":\"synthetic_reopen\",\"files\":{SYNTHETIC_FILES},\"resume_load_us\":{resume_load_us},\"private_before_bytes\":{},\"private_after_bytes\":{},\"loaded_count\":{},\"rank_first_page_us\":{rank_first_us},\"rank_final_page_us\":{rank_final_us},\"rank_page_count\":{rank_count},\"rank_fingerprint\":\"{rank_fingerprint:016x}\",\"next_page_first_us\":{next_first_us},\"next_page_final_us\":{next_final_us},\"next_page_count\":{next_count},\"next_page_fingerprint\":\"{next_fingerprint:016x}\"}}",
        memory_before.private,
        memory_after.private,
        loaded.len(),
    );
    Ok(())
}

fn required_path(name: &str) -> Result<PathBuf> {
    let path = std::env::var_os(name)
        .map(PathBuf::from)
        .with_context(|| format!("set {name} to a stable dedicated absolute path"))?;
    ensure!(path.is_absolute(), "{name} must be absolute");
    Ok(path)
}

fn seed_real_fixture(root: &Path) -> Result<()> {
    for i in 0..REAL_FILES {
        let group = i / 64;
        let dir = root.join(format!("group-{group:02}"));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("common-report-{i:04}.txt"));
        if !path.exists() {
            std::fs::write(path, format!("deterministic fixture row {i}\n"))?;
        }
    }
    Ok(())
}

fn bench_index_root(path: &Path) -> Result<IndexRoot> {
    Ok(IndexRoot {
        path: path.to_owned(),
        identity: fyler_fsops::catalog::current_root_identity(path)
            .context("benchmark root identity unavailable")?,
        volume: None,
    })
}

fn drive_query(
    handle: &Handle,
    feed: &mut QueryFeed,
    store: &Store,
    live: &Live,
    query: &str,
) -> Result<(u128, u128, u64, usize)> {
    drive_page(handle, feed, store, live, query, 0)
}

fn drive_next_page(
    handle: &Handle,
    feed: &mut QueryFeed,
    store: &Store,
    live: &Live,
    query: &str,
) -> Result<(u128, u128, u64, usize)> {
    ensure!(handle.next_page(), "query has no next page");
    drive_page(handle, feed, store, live, query, 1)
}

fn drive_page(
    handle: &Handle,
    feed: &mut QueryFeed,
    store: &Store,
    live: &Live,
    query: &str,
    page: u64,
) -> Result<(u128, u128, u64, usize)> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(30);
    let mut first = None;
    for _ in 0..100_000 {
        feed.tick(&handle.shared, store, [live]);
        let snapshot = handle.snapshot();
        let is_current =
            handle.current_snapshot(&snapshot) && snapshot.query == query && snapshot.page == page;
        if is_current
            && ((!snapshot.searching && !snapshot.results.is_empty())
                || !snapshot.preview.is_empty())
        {
            first.get_or_insert(started.elapsed().as_micros());
        }
        if is_current && feed.progress.finished {
            ensure!(!snapshot.searching, "query snapshot still searching");
            ensure!(!snapshot.results.is_empty(), "query page is empty");
            let finished = started.elapsed().as_micros();
            let fingerprint = hits_fingerprint(&snapshot.results);
            return Ok((
                first.context("query never published a nonempty current page")?,
                finished,
                fingerprint,
                snapshot.results.len(),
            ));
        }
        ensure!(
            Instant::now() < deadline,
            "query exceeded 30-second benchmark bound"
        );
        if !feed.continue_now {
            std::thread::yield_now();
        }
    }
    anyhow::bail!("query did not finish")
}

fn hits_fingerprint(hits: &[Hit]) -> u64 {
    hits.iter().fold(0xcbf29ce484222325, |hash, hit| {
        hit.relative.bytes().chain([0xff]).fold(hash, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
        })
    })
}

fn directory_bytes(path: &Path) -> Result<u64> {
    let mut bytes = 0u64;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if metadata.is_dir() {
            bytes = bytes.saturating_add(directory_bytes(&entry.path())?);
        } else {
            bytes = bytes.saturating_add(metadata.len());
        }
    }
    Ok(bytes)
}

struct MemoryCounters {
    private: u64,
}

#[cfg(target_os = "linux")]
fn memory_counters() -> Result<MemoryCounters> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let line = status
        .lines()
        .find(|line| line.starts_with("RssAnon:"))
        .context("missing RssAnon in /proc/self/status")?;
    let private = line
        .split_whitespace()
        .nth(1)
        .context("malformed process memory counter")?
        .parse::<u64>()?
        .saturating_mul(1024);
    Ok(MemoryCounters { private })
}

#[cfg(windows)]
fn memory_counters() -> Result<MemoryCounters> {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_nonpaged_pool_usage: usize,
        quota_nonpaged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            size: u32,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
    }
    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_nonpaged_pool_usage: 0,
        quota_nonpaged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
        private_usage: 0,
    };
    let size = counters.cb;
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    ensure!(ok != 0, "GetProcessMemoryInfo failed");
    Ok(MemoryCounters {
        private: counters.private_usage as u64,
    })
}

#[cfg(not(any(target_os = "linux", windows)))]
fn memory_counters() -> Result<MemoryCounters> {
    anyhow::bail!("private process counters are unsupported on this target")
}
