//! Read-only filesystem boundary for the separately scheduled filename index.
#[cfg(windows)]
mod bulk;
#[cfg(all(windows, test))]
mod bulk_tests;
mod continuity;
#[cfg(any(test, windows))]
mod directory_notifications;
#[cfg(windows)]
pub mod journal;
#[cfg(windows)]
mod load;
mod local;
mod notices;
#[cfg(windows)]
pub use continuity::PowerNotifications;
pub use continuity::{note_discontinuity, revision};
#[cfg(windows)]
pub use load::BuildLoad;
pub use local::record_local_changes;
pub use notices::IndexLease;

use std::fs::{self, ReadDir};
use std::path::{Path, PathBuf};
use std::{collections::BTreeSet, sync::Arc};

use anyhow::{Context, Result, ensure};
use fyler_core::{fileinfo::EntryMeta, tree::EntryKind, undo::FileIdentity};
#[cfg(not(windows))]
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexRoot {
    pub path: PathBuf,
    pub identity: FileIdentity,
    // The volume GUID is retained in addition to the opened root/file ID
    // for local drives. A different disk reusing a letter is not current.
    pub volume: Option<PathBuf>,
}
impl IndexRoot {
    pub fn current(&self) -> bool {
        let current =
            crate::catalog::current_root_identity(&self.path).as_ref() == Some(&self.identity);
        #[cfg(windows)]
        let current = current
            && self.volume.as_ref().is_none_or(|expected| {
                crate::drives::VolumeLocation::capture(&self.path)
                    .is_ok_and(|location| &location.volume_device() == expected)
            });
        current
    }
}

#[derive(Debug)]
pub struct Entry {
    pub relative: String,
    pub kind: EntryKind,
    pub identity: FileIdentity,
    pub meta: EntryMeta,
}
#[derive(Debug, Default)]
pub struct ScanSummary {
    pub observed: u64,
    pub inaccessible: u64,
}

struct Level {
    relative: String,
    children: ReadDir,
    pending: std::vec::IntoIter<Entry>,
}

impl Level {
    fn new(relative: String, children: ReadDir) -> Self {
        Self {
            relative,
            children,
            pending: Vec::new().into_iter(),
        }
    }
}
/// Enumerate metadata without reading file contents or following reparse points.
pub fn walk(
    root: &IndexRoot,
    excluded: &Exclusions,
    still_current: impl FnMut() -> bool,
    emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    if excluded.is_pruned(root, &root.path) {
        return Ok(ScanSummary::default());
    }
    #[cfg(windows)]
    if crate::directory_page::fixed_ntfs(&root.path)? {
        return bulk::walk(root, excluded, still_current, emit);
    }
    let stack = vec![Level::new(
        String::new(),
        fs::read_dir(crate::long_path::to_fs(&root.path))?,
    )];
    walk_from(
        root,
        excluded,
        stack,
        0,
        ScanSummary::default(),
        still_current,
        emit,
    )
}

/// Walk a user-selected directory. Defaults above `folder` are unlocked for
/// this operation; hard masks, permanent areas, and nested defaults remain.
pub fn walk_scoped(
    root: &IndexRoot,
    folder: &Path,
    recursive: bool,
    excluded: &Exclusions,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    ensure!(
        excluded.allows_scope(root, folder),
        "Scope is excluded or redirected"
    );
    let mut components = folder.components();
    for _ in root.path.components() {
        components.next();
    }
    let relative = components.as_path();
    let relative = relative.to_string_lossy().replace('\\', "/");
    ensure!(
        relative.is_empty() || safe_relative(&relative),
        "Invalid scope"
    );
    let mut scope_policy = excluded.clone();
    scope_policy
        .defaults
        .retain(|default| !within_path(folder, default));
    scope_policy.scope = Some(folder.to_owned());
    let mut summary = ScanSummary::default();
    #[cfg(windows)]
    let mut scope_id = relative.is_empty().then_some(root.identity.file);
    if !relative.is_empty()
        && let Some((identity, meta)) = current_entry(root, &relative, EntryKind::Dir)
    {
        #[cfg(windows)]
        {
            scope_id = Some(identity.file);
        }
        emit(Entry {
            relative: relative.clone(),
            kind: EntryKind::Dir,
            identity,
            meta,
        })?;
        summary.observed += 1;
    }
    ensure!(still_current() && root.current(), "Index scope retired");
    #[cfg(windows)]
    if crate::directory_page::fixed_ntfs(&root.path)? {
        let Some(scope_id) = scope_id else {
            summary.inaccessible += 1;
            return Ok(summary);
        };
        return bulk::walk_from(
            root,
            &scope_policy,
            relative,
            scope_id,
            recursive,
            still_current,
            emit,
        )
        .map(|walked| ScanSummary {
            observed: summary.observed + walked.observed,
            inaccessible: summary.inaccessible + walked.inaccessible,
        });
    }
    if !recursive {
        return walk_shallow(
            root,
            folder,
            &relative,
            &scope_policy,
            still_current,
            emit,
            summary,
        );
    }
    let stack = vec![Level::new(
        relative.clone(),
        fs::read_dir(crate::long_path::to_fs(folder))?,
    )];
    let depth = relative
        .split('/')
        .count()
        .saturating_sub(usize::from(relative.is_empty()));
    walk_from(
        root,
        &scope_policy,
        stack,
        depth,
        summary,
        still_current,
        emit,
    )
}

fn walk_shallow(
    root: &IndexRoot,
    folder: &Path,
    relative: &str,
    excluded: &Exclusions,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
    mut summary: ScanSummary,
) -> Result<ScanSummary> {
    let mut level = Level::new(
        relative.to_owned(),
        fs::read_dir(crate::long_path::to_fs(folder))?,
    );
    while let Some(first) = level.children.next() {
        ensure!(still_current(), "Index walk interrupted");
        for entry in prepare_sibling_batch(root, &mut level, first, excluded, &mut summary) {
            emit(entry)?;
            summary.observed += 1;
        }
    }
    Ok(summary)
}

fn walk_from(
    root: &IndexRoot,
    excluded: &Exclusions,
    mut stack: Vec<Level>,
    base_depth: usize,
    mut summary: ScanSummary,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    while let Some(level) = stack.last_mut() {
        ensure!(still_current(), "Index walk interrupted");
        let Some(candidate) = level.pending.next() else {
            let Some(first) = level.children.next() else {
                stack.pop();
                continue;
            };
            level.pending =
                prepare_sibling_batch(root, level, first, excluded, &mut summary).into_iter();
            continue;
        };
        if candidate.kind == EntryKind::Dir {
            let absolute = root.path.join(&candidate.relative);
            if excluded.is_pruned(root, &absolute)
                || candidate.meta.is_placeholder
                || stack.len() + base_depth >= 128
                || crate::catalog::current_root_identity(&absolute).as_ref()
                    != Some(&candidate.identity)
            {
                if stack.len() + base_depth >= 128 {
                    summary.inaccessible += 1;
                }
            } else {
                match fs::read_dir(crate::long_path::to_fs(&absolute)) {
                    Ok(children) => stack.push(Level::new(candidate.relative.clone(), children)),
                    Err(_) => {
                        summary.inaccessible += 1;
                        continue;
                    }
                }
            }
        }
        ensure!(still_current(), "Index walk interrupted");
        emit(candidate)?;
        summary.observed += 1;
    }
    ensure!(
        still_current() && root.current(),
        "Index volume changed while enumerating"
    );
    Ok(summary)
}
fn index_kind(metadata: &fs::Metadata) -> Option<EntryKind> {
    if crate::scan::is_link_or_reparse(metadata) && !crate::scan::is_placeholder(metadata) {
        Some(EntryKind::Symlink)
    } else if metadata.is_dir() {
        Some(EntryKind::Dir)
    } else if metadata.is_file() {
        Some(EntryKind::File)
    } else {
        None
    }
}
#[cfg(windows)]
fn capture_index_identity(path: &Path) -> Option<FileIdentity> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        },
    };
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
        .custom_flags(
            (FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT)
                .0,
        )
        .open(crate::long_path::to_fs(path))
        .ok()?;
    crate::identity::capture_handle_identity(HANDLE(file.as_raw_handle())).ok()
}
#[cfg(not(windows))]
fn capture_index_identity(path: &Path) -> Option<FileIdentity> {
    crate::identity::capture_identity(path).ok()
}

fn prepare_sibling_batch(
    root: &IndexRoot,
    level: &mut Level,
    first: std::io::Result<fs::DirEntry>,
    excluded: &Exclusions,
    summary: &mut ScanSummary,
) -> Vec<Entry> {
    #[cfg(windows)]
    let Some(parent) = crate::catalog::IndexParent::open(&root.path, &level.relative) else {
        summary.inaccessible += 1;
        return Vec::new();
    };
    const SIBLING_BATCH_SIZE: usize = 128;
    let mut batch = Vec::with_capacity(SIBLING_BATCH_SIZE);
    for child in std::iter::once(first).chain(level.children.by_ref().take(SIBLING_BATCH_SIZE - 1))
    {
        let Ok(entry) = child else {
            summary.inaccessible += 1;
            continue;
        };
        let absolute = entry.path();
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            summary.inaccessible += 1;
            continue;
        };
        let relative = if level.relative.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", level.relative)
        };
        if !safe_relative(&relative) {
            summary.inaccessible += 1;
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            summary.inaccessible += 1;
            continue;
        };
        if level.relative.is_empty() && permanent_system_entry(root, name, &metadata) {
            continue;
        }
        let Some(kind) = index_kind(&metadata) else {
            continue;
        };
        if excluded.excludes(&root.path, &absolute) {
            continue;
        }
        #[cfg(windows)]
        let checked = if kind == EntryKind::Symlink || crate::scan::is_placeholder(&metadata) {
            current_entry(root, &relative, kind)
        } else {
            parent.child(&absolute, kind)
        };
        #[cfg(not(windows))]
        let checked = current_entry(root, &relative, kind);
        match checked {
            Some((identity, meta)) if identity.volume == root.identity.volume => {
                batch.push(Entry {
                    relative,
                    kind,
                    identity,
                    meta,
                });
            }
            Some(_) => (),
            None => summary.inaccessible += 1,
        }
    }
    batch
}

pub fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 32_768
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains(['\\', ':', '\0'])
                && !part.ends_with(['.', ' '])
        })
}

/// Component-by-component containment, not a string prefix.
pub fn within_path(path: &Path, prefix: &Path) -> bool {
    #[cfg(windows)]
    {
        let prefix = crate::long_path::from_fs(prefix);
        let path = crate::long_path::from_fs(path);
        let mut parts = path.components();
        prefix.components().all(|c| {
            parts
                .next()
                .is_some_and(|a| same_component(a.as_os_str(), c.as_os_str()))
        })
    }
    #[cfg(not(windows))]
    {
        path.starts_with(prefix)
    }
}

/// Admit a normal folder on the verified directly mounted drive, not an
/// alias or a different volume mounted within that drive.
#[cfg(any(windows, test))]
fn mounted_drive_contains(bound: &Path, drive: &Path, path: &Path) -> bool {
    within_path(bound, drive) && within_path(drive, bound) && within_path(path, bound)
}

pub fn valid_exclusion_target(root: &IndexRoot, path: &Path) -> bool {
    if !root.current() || !within_path(path, &root.path) {
        return false;
    }
    let parts = path
        .components()
        .skip(root.path.components().count())
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return root.current();
    }
    let Some(parts) = parts
        .iter()
        .map(|part| match part {
            std::path::Component::Normal(p) => p.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let relative = parts.join("/");
    if !safe_relative(&relative) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(crate::long_path::to_fs(path)) else {
        return false;
    };
    if crate::scan::is_link_or_reparse(&meta) {
        return false;
    }
    let kind = if meta.is_dir() {
        EntryKind::Dir
    } else if meta.is_file() {
        EntryKind::File
    } else {
        return false;
    };
    crate::catalog::current_candidate(&root.path, &relative, kind, true).is_some_and(
        |(id, attrs)| {
            !attrs.is_placeholder
                && id.volume == root.identity.volume
                && (kind == EntryKind::File
                    || crate::catalog::current_root_identity(path).as_ref() == Some(&id))
        },
    ) && root.current()
}

/// One exclusion policy for enumeration and notifications. Absolute paths
/// include manual rules and the cache; automatic fixed-drive scopes also
/// skip exact directory names wherever they occur below that scope root.
#[derive(Clone, Default)]
pub struct Exclusions {
    paths: Vec<PathBuf>,
    defaults: Vec<PathBuf>,
    automatic: bool,
    scope: Option<PathBuf>,
}

impl Exclusions {
    pub fn new(paths: Vec<PathBuf>, automatic: bool) -> Self {
        Self {
            paths,
            defaults: Vec::new(),
            automatic,
            scope: None,
        }
    }

    /// Stable key for the effective pruning policy used by persisted indexes.
    pub fn cache_key(&self) -> Vec<u8> {
        let mut entries = self
            .paths
            .iter()
            .map(|path| policy_path(path))
            .collect::<Vec<_>>();
        entries.sort();
        entries.dedup();
        let mut defaults = self
            .defaults
            .iter()
            .map(|path| policy_path(path))
            .collect::<Vec<_>>();
        defaults.sort();
        defaults.dedup();
        let mut key = vec![u8::from(self.automatic)];
        append_policy_paths(&mut key, &entries);
        append_policy_paths(&mut key, &defaults);
        match &self.scope {
            Some(scope) => {
                key.push(1);
                append_policy_paths(&mut key, &[policy_path(scope)]);
            }
            None => key.push(0),
        }
        key
    }

    /// Add exact default-pruned directories. An explicitly registered root
    /// inside one may be searched, while nested defaults remain active.
    pub fn with_defaults(mut self, dirs: Vec<PathBuf>) -> Self {
        self.defaults = dirs;
        self
    }

    pub fn allows_scope(&self, root: &IndexRoot, target: &Path) -> bool {
        if !root.current()
            || !within_path(target, &root.path)
            || self.paths.iter().any(|mask| within_path(target, mask))
        {
            return false;
        }
        let mut path = root.path.clone();
        for (depth, component) in target
            .components()
            .skip(root.path.components().count())
            .enumerate()
        {
            let std::path::Component::Normal(name) = component else {
                return false;
            };
            path.push(name);
            let Ok(metadata) = fs::symlink_metadata(crate::long_path::to_fs(&path)) else {
                return false;
            };
            if crate::scan::is_link_or_reparse(&metadata)
                || (depth == 0 && permanent_system_entry(root, &name.to_string_lossy(), &metadata))
                || !metadata.is_dir()
                || self.paths.iter().any(|mask| within_path(&path, mask))
            {
                return false;
            }
        }
        root.current()
    }

    pub fn is_pruned(&self, root: &IndexRoot, target: &Path) -> bool {
        if self.paths.iter().any(|mask| within_path(target, mask)) {
            return true;
        }
        if !within_path(target, &root.path) || target == root.path {
            return false;
        }
        let exact_default = self.defaults.iter().any(|default| {
            within_path(target, default)
                && !within_path(&root.path, default)
                && !self
                    .scope
                    .as_ref()
                    .is_some_and(|scope| within_path(scope, default))
        });
        let generic_root = self
            .scope
            .as_ref()
            .filter(|scope| within_path(target, scope))
            .unwrap_or(&root.path);
        let generic_default = self.automatic
            && target
                .ancestors()
                .take_while(|path| within_path(path, generic_root))
                .take_while(|path| !within_path(generic_root, path))
                .any(generic_default_path);
        exact_default || generic_default
    }

    /// Notification leaves are ambiguous; only prune known directory ancestors.
    fn excludes(&self, root: &Path, path: &Path) -> bool {
        if self.paths.iter().any(|p| within_path(path, p)) {
            return true;
        }
        if self.defaults.iter().any(|p| {
            within_path(path, p)
                && !within_path(p, path)
                && !within_path(root, p)
                && !self
                    .scope
                    .as_ref()
                    .is_some_and(|scope| within_path(scope, p))
        }) {
            return true;
        }
        if !self.automatic || !within_path(path, root) {
            return false;
        }
        let effective_root = self
            .scope
            .as_deref()
            .filter(|scope| within_path(path, scope))
            .unwrap_or(root);
        path.parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .take_while(|ancestor| within_path(ancestor, effective_root))
            .take_while(|ancestor| !within_path(effective_root, ancestor))
            .any(generic_default_path)
    }
    /// Check a listed child when its containing directory has already passed
    /// the exclusion policy. Only an exact hard mask can newly exclude it.
    #[cfg(windows)]
    fn excludes_child(&self, path: &Path) -> bool {
        if self.paths.is_empty() {
            return false;
        }
        let path = crate::long_path::from_fs(path);
        self.paths
            .iter()
            .any(|mask| same_path(&path, &crate::long_path::from_fs(mask)))
    }
}

fn policy_path(path: &Path) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().as_bytes().to_vec()
    }
}

fn append_policy_paths(key: &mut Vec<u8>, paths: &[Vec<u8>]) {
    key.extend_from_slice(&(paths.len() as u64).to_le_bytes());
    for path in paths {
        key.extend_from_slice(&(path.len() as u64).to_le_bytes());
        key.extend_from_slice(path);
    }
}

fn generic_default_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if [
        "node_modules",
        "__pycache__",
        ".git",
        ".svn",
        ".hg",
        ".next",
        ".nuxt",
        ".turbo",
        ".venv",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        ".tox",
        ".nox",
        ".gradle",
        ".cache",
    ]
    .iter()
    .any(|excluded| name.eq_ignore_ascii_case(excluded))
    {
        return true;
    }
    #[cfg(windows)]
    if ["$Recycle.Bin", "System Volume Information"]
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(excluded))
    {
        return true;
    }
    let Some(parent) = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    (parent.eq_ignore_ascii_case(".cargo")
        && ["registry", "git"]
            .iter()
            .any(|part| name.eq_ignore_ascii_case(part)))
        || (parent.eq_ignore_ascii_case(".m2") && name.eq_ignore_ascii_case("repository"))
        || (parent.eq_ignore_ascii_case(".nuget") && name.eq_ignore_ascii_case("packages"))
}
#[cfg(windows)]
fn same_component(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(right);
    }
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    // Both slices have explicit lengths and remain live through this call.
    unsafe { CompareStringOrdinal(&left, &right, true) == CSTR_EQUAL }
}
#[cfg(windows)]
fn same_path(left: &Path, right: &Path) -> bool {
    let mut left = left.components();
    let mut right = right.components();
    loop {
        match (left.next(), right.next()) {
            (Some(left), Some(right)) if same_component(left.as_os_str(), right.as_os_str()) => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}
fn permanent_system_entry(root: &IndexRoot, name: &str, metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        permanent_system_attributes(root, name, metadata.file_attributes())
    }
    #[cfg(not(windows))]
    {
        let _ = (root, name, metadata);
        false
    }
}

#[cfg(windows)]
fn permanent_system_attributes(root: &IndexRoot, name: &str, attributes: u32) -> bool {
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SYSTEM;
    root.volume.is_some()
        && root.path.components().count() == 2
        && attributes & FILE_ATTRIBUTE_SYSTEM.0 != 0
        && [
            "$Recycle.Bin",
            "System Volume Information",
            "Recovery",
            "pagefile.sys",
            "hiberfil.sys",
            "swapfile.sys",
        ]
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(excluded))
}

/// Session-only watcher. One worker atomically drains coalesced paths.
pub struct IndexWatch {
    #[cfg(not(windows))]
    _watcher: RecommendedWatcher,
    #[cfg(windows)]
    _watcher: directory_notifications::NativeWatcher,
    journal: Arc<notices::Notices>,
}
impl IndexWatch {
    pub fn start(root: &IndexRoot, excluded: Exclusions) -> Result<Self> {
        let journal = Arc::new(notices::Notices::waking_current_thread());
        local::subscribe(root, &excluded, &journal);
        #[cfg(windows)]
        let watcher =
            directory_notifications::NativeWatcher::start(root, excluded, journal.clone())?;
        #[cfg(not(windows))]
        let watcher = {
            use notify::event::{CreateKind, MetadataKind, ModifyKind, RemoveKind};
            let writer = journal.clone();
            let watch_root = root.path.clone();
            let mut watcher =
                notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    let Ok(event) = event else {
                        writer.record(Err("filesystem watcher reported an error"));
                        return;
                    };
                    if event.need_rescan() || event.paths.is_empty() || event.paths.len() > 4 {
                        writer.record(Err(
                            "watcher requested rescan or returned an invalid path count",
                        ));
                        return;
                    }
                    if matches!(event.kind, EventKind::Access(_)) {
                        return;
                    }
                    let known = matches!(
                        event.kind,
                        EventKind::Create(CreateKind::File | CreateKind::Folder | CreateKind::Any)
                            | EventKind::Remove(
                                RemoveKind::File | RemoveKind::Folder | RemoveKind::Any
                            )
                            | EventKind::Modify(ModifyKind::Name(_) | ModifyKind::Data(_))
                            | EventKind::Modify(ModifyKind::Metadata(
                                MetadataKind::Permissions
                                    | MetadataKind::Ownership
                                    | MetadataKind::WriteTime
                            ))
                    );
                    if !known {
                        writer.record(Err("unknown notification kind"));
                        return;
                    }
                    record_notification_paths(&writer, &watch_root, &excluded, event.paths);
                })
                .context("Index notifications are not available")?;
            watcher.watch(&root.path, RecursiveMode::Recursive)?;
            watcher
        };
        Ok(Self {
            _watcher: watcher,
            journal,
        })
    }

    pub fn lease(&self) -> IndexLease {
        self.journal.lease()
    }

    pub fn drain(&self) -> std::result::Result<(IndexLease, BTreeSet<PathBuf>), &'static str> {
        self.journal.drain()
    }

    pub fn retire(&self) {
        self.journal.retire();
    }
}
impl Drop for IndexWatch {
    fn drop(&mut self) {
        self.journal.retire();
    }
}

/// Both native notification sources use exactly the same scope/exclusion and
/// bounded-journal checks. An ambiguous batch is never partially admitted.
fn record_notification_paths(
    journal: &notices::Notices,
    root: &Path,
    excluded: &Exclusions,
    paths: Vec<PathBuf>,
) {
    let mut admitted = Vec::with_capacity(paths.len());
    for path in paths {
        // Prove containment and ordinary relative components first. An
        // excluded, very deep cache path need not satisfy the stored-name
        // length limit, but malformed paths must never be admitted.
        if !within_path(&path, root)
            || path.components().count() <= root.components().count()
            || !path
                .components()
                .skip(root.components().count())
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            journal.record(Err("notification path outside scope or ambiguous"));
            return;
        }
        if excluded.excludes(root, &path) {
            continue;
        }
        if path.as_os_str().len() > 4_096 || notification_leaf_from_root(root, &path).is_err() {
            journal.record(Err("notification path is outside or exceeds scope"));
            return;
        }
        admitted.push(path);
    }
    if !admitted.is_empty() {
        journal.record(Ok(admitted));
    }
}

fn notification_leaf_from_root(root: &Path, path: &Path) -> Result<String> {
    ensure!(
        within_path(path, root),
        "Index notification outside its observed scope"
    );
    let parts = path
        .components()
        .skip(root.components().count())
        .map(|component| match component {
            std::path::Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .context("Unknown indexed path component")?;
    let relative = parts.join("/");
    ensure!(safe_relative(&relative), "Unusable index notification path");
    Ok(relative)
}

/// Turn an absolute OS notification into a scoped relative path without
/// following anything. Ambiguity fails closed.
pub fn notification_leaf(root: &IndexRoot, path: &Path) -> Result<String> {
    notification_leaf_from_root(&root.path, path)
}

/// Reconcile one changed path and its descendants without enumerating siblings.
/// A missing target has an empty post-image; unverified rows are never emitted.
pub fn walk_change(
    root: &IndexRoot,
    relative: &str,
    excluded: &Exclusions,
    mut still_current: impl FnMut() -> bool,
    mut emit: impl FnMut(Entry) -> Result<()>,
) -> Result<ScanSummary> {
    ensure!(safe_relative(relative), "Invalid changed path");
    ensure!(root.current() && still_current(), "Index scope retired");
    let mut path = root.path.clone();
    let mut kind = EntryKind::Dir;
    let unavailable = || ScanSummary {
        observed: 0,
        inaccessible: 1,
    };
    let mut components = relative.split('/').enumerate().peekable();
    while let Some((depth, component)) = components.next() {
        ensure!(still_current(), "Index scope retired");
        path.push(component);
        if excluded.excludes(&root.path, &path) {
            return Ok(ScanSummary::default());
        }
        let metadata = match fs::symlink_metadata(crate::long_path::to_fs(&path)) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ScanSummary::default()),
            Err(_) => return Ok(unavailable()),
        };
        if depth == 0 && permanent_system_entry(root, component, &metadata) {
            return Ok(ScanSummary::default());
        }
        kind = match index_kind(&metadata) {
            Some(kind) => kind,
            None => return Ok(ScanSummary::default()),
        };
        if components.peek().is_some()
            && (kind != EntryKind::Dir || crate::scan::is_placeholder(&metadata))
        {
            return Ok(ScanSummary::default());
        }
        if kind == EntryKind::Dir && depth >= 127 {
            return Ok(unavailable());
        }
    }
    let pruned_directory = kind == EntryKind::Dir && excluded.is_pruned(root, &path);
    let (identity, attrs) = match current_entry(root, relative, kind) {
        Some(candidate) => candidate,
        None => return Ok(unavailable()),
    };
    if identity.volume != root.identity.volume {
        return Ok(ScanSummary::default());
    }
    if kind == EntryKind::Dir
        && !pruned_directory
        && !attrs.is_placeholder
        && crate::catalog::current_root_identity(&path).as_ref() != Some(&identity)
    {
        return Ok(unavailable());
    }
    #[cfg(windows)]
    match authoritative_spelling(&path, &identity, kind) {
        Ok(true) => (),
        Ok(false) => return Ok(ScanSummary::default()),
        Err(_) => return Ok(unavailable()),
    }
    #[cfg(windows)]
    let id = identity.file;
    #[cfg(windows)]
    let bulk_directory = kind == EntryKind::Dir
        && !pruned_directory
        && !attrs.is_placeholder
        && crate::directory_page::fixed_ntfs(&root.path)?;
    #[cfg(not(windows))]
    let bulk_directory = false;
    let children = if kind == EntryKind::Dir
        && !pruned_directory
        && !attrs.is_placeholder
        && !bulk_directory
    {
        match fs::read_dir(crate::long_path::to_fs(&path)) {
            Ok(children) => Some(children),
            Err(_) => return Ok(unavailable()),
        }
    } else {
        None
    };
    ensure!(still_current(), "Index walk interrupted");
    emit(Entry {
        relative: relative.to_owned(),
        kind,
        identity,
        meta: attrs,
    })?;
    #[cfg(windows)]
    if bulk_directory {
        return bulk::walk_from(
            root,
            excluded,
            relative.to_owned(),
            id,
            true,
            &mut still_current,
            &mut emit,
        )
        .map(|walked| ScanSummary {
            observed: 1 + walked.observed,
            inaccessible: walked.inaccessible,
        });
    }
    if let Some(children) = children {
        let stack = vec![Level::new(relative.to_owned(), children)];
        walk_from(
            root,
            excluded,
            stack,
            relative.split('/').count(),
            ScanSummary {
                observed: 1,
                inaccessible: 0,
            },
            &mut still_current,
            &mut emit,
        )
    } else {
        ensure!(
            still_current() && root.current(),
            "Index scope changed during reconciliation"
        );
        Ok(ScanSummary {
            observed: 1,
            inaccessible: 0,
        })
    }
}
/// Read current index metadata without opening file contents or hydrating a
/// cloud placeholder. Unlike catalog candidates this admits reparse entries.
pub fn current_entry(
    root: &IndexRoot,
    relative: &str,
    expected: EntryKind,
) -> Option<(FileIdentity, EntryMeta)> {
    if !safe_relative(relative) || !root.current() {
        return None;
    }
    let parts = relative.split('/').collect::<Vec<_>>();
    let mut path = root.path.clone();
    for name in &parts[..parts.len().saturating_sub(1)] {
        path.push(name);
        let parent = fs::symlink_metadata(crate::long_path::to_fs(&path)).ok()?;
        if !parent.is_dir() || crate::scan::is_link_or_reparse(&parent) {
            return None;
        }
    }
    let name = parts.last()?;
    path.push(name);
    let metadata = fs::symlink_metadata(crate::long_path::to_fs(&path)).ok()?;
    let kind = index_kind(&metadata)?;
    (kind == expected).then(|| {
        Some((
            capture_index_identity(&path)?,
            crate::scan::meta_from_metadata(std::ffi::OsStr::new(name), &metadata),
        ))
    })?
}

#[cfg(windows)]
fn authoritative_spelling(path: &Path, id: &FileIdentity, kind: EntryKind) -> Result<bool> {
    use std::os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
            GetFinalPathNameByHandleW,
        },
    };
    let flags =
        FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS;
    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags(flags.0)
        .open(crate::long_path::to_fs(path))?;
    let metadata = file.metadata()?;
    path.file_name().context("Missing notified name")?;
    ensure!(
        index_kind(&metadata) == Some(kind),
        "Notified spelling changed to an unexpected object"
    );
    let handle = HANDLE(file.as_raw_handle());
    ensure!(
        &crate::identity::capture_handle_identity(handle)? == id,
        "Notified path changed during spelling validation"
    );
    let mut name = vec![0; 32_768];
    let len =
        unsafe { GetFinalPathNameByHandleW(handle, &mut name, FILE_NAME_NORMALIZED) } as usize;
    ensure!(len > 0 && len < name.len(), "Notified spelling unavailable");
    let actual = PathBuf::from(std::ffi::OsString::from_wide(&name[..len]));
    Ok(actual.file_name() == path.file_name())
}
/// Parse only literal absolute Windows drive paths or UNC share paths.
/// Lexical admission never contacts a drive, resolves a share, or reads a directory.
pub fn explicit_path(input: &str) -> Option<PathBuf> {
    if input.is_empty()
        || input.len() > 1024
        || input.contains(['/', '\0'])
        || input.chars().any(char::is_control)
    {
        return None;
    }
    let tail = if let Some(unc) = input.strip_prefix(r"\\") {
        let host_parts = unc.trim_end_matches('\\').split('\\').count();
        if host_parts < 2 {
            return None;
        }
        unc
    } else {
        let bytes = input.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
        {
            return None;
        }
        &input[3..]
    };
    if !tail.is_empty()
        && !tail.trim_end_matches('\\').split('\\').all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.contains([':', '?', '*', '"', '<', '>', '|'])
                && !part.ends_with(['.', ' '])
        })
    {
        return None;
    }
    Some(PathBuf::from(input))
}

#[cfg(windows)]
mod windows_io {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::{
        Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW},
        System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
            THREAD_MODE_BACKGROUND_END,
        },
    };
    use windows::core::PCWSTR;

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    fn confirmed_internal(volume: &Path) -> bool {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BusTypeAta, BusTypeNvme, BusTypeSas, BusTypeSata, FILE_SHARE_DELETE,
                FILE_SHARE_READ, FILE_SHARE_WRITE, STORAGE_BUS_TYPE,
            },
            System::{
                IO::DeviceIoControl,
                Ioctl::{
                    IOCTL_STORAGE_GET_HOTPLUG_INFO, IOCTL_STORAGE_QUERY_PROPERTY,
                    PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR, STORAGE_HOTPLUG_INFO,
                    STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
                },
            },
        };
        let Ok(open) = fs::OpenOptions::new()
            .access_mode(0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            .open(volume)
        else {
            return false;
        };
        let handle = HANDLE(open.as_raw_handle());
        let mut hotplug = [0u8; std::mem::size_of::<STORAGE_HOTPLUG_INFO>()];
        let mut got = 0;
        // Metadata-only FILE_ANY_ACCESS control requests on this volume. Do
        // not infer an internal disk if either storage query is unavailable.
        if unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_GET_HOTPLUG_INFO,
                None,
                0,
                Some(hotplug.as_mut_ptr().cast()),
                hotplug.len() as u32,
                Some(&mut got),
                None,
            )
        }
        .is_err()
            || (got as usize) < hotplug.len()
            || hotplug[std::mem::offset_of!(STORAGE_HOTPLUG_INFO, MediaRemovable)] != 0
            || hotplug[std::mem::offset_of!(STORAGE_HOTPLUG_INFO, MediaHotplug)] != 0
            || hotplug[std::mem::offset_of!(STORAGE_HOTPLUG_INFO, DeviceHotplug)] != 0
        {
            return false;
        }
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut data = [0u8; 4096];
        let bus_offset = std::mem::offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType);
        // Parse only returned byte ranges; don't reinterpret driver data as
        // a Rust struct containing bool or enum fields.
        if unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                Some((&raw const query).cast()),
                std::mem::size_of_val(&query) as u32,
                Some(data.as_mut_ptr().cast()),
                data.len() as u32,
                Some(&mut got),
                None,
            )
        }
        .is_err()
            || (got as usize) < bus_offset + 4
            || data[std::mem::offset_of!(STORAGE_DEVICE_DESCRIPTOR, RemovableMedia)] != 0
        {
            return false;
        }
        let bus = STORAGE_BUS_TYPE(i32::from_le_bytes(
            data[bus_offset..bus_offset + 4].try_into().unwrap(),
        ));
        [BusTypeAta, BusTypeSata, BusTypeNvme, BusTypeSas].contains(&bus)
    }

    pub fn explicit_root(typed: &str) -> Result<IndexRoot> {
        let path = explicit_path(typed).context("Enter an absolute drive folder or UNC share")?;
        let drive = path
            .ancestors()
            .last()
            .context("Missing drive or share root")?;
        frugal_ancestry(&path)?;
        let mut input = wide(drive);
        if !input.ends_with(&[u16::from(b'\\'), 0]) {
            input.pop();
            input.extend([u16::from(b'\\'), 0]);
        }
        // A mapped network path is accepted only because this exact path was
        // typed by the user. Discovered drives never pass through this branch.
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(input.as_ptr())) };
        let volume = if typed.starts_with(r"\\") {
            ensure!(drive_type == 4, "The UNC share is not available");
            None
        } else if drive_type == 4 {
            None
        } else {
            ensure!(
                matches!(drive_type, 2 | 3),
                "Choose a directly mounted drive or use the UNC share name"
            );
            let drive_location = crate::drives::VolumeLocation::capture(drive)?;
            let location = crate::drives::VolumeLocation::capture(&path)?;
            let volume = location.volume_device();
            ensure!(
                drive_location.volume_device() == volume
                    && drive_location
                        .mounted_paths()?
                        .iter()
                        .any(|bound| mounted_drive_contains(bound, drive, &path)),
                "Aliased drives and redirected folders are not indexed"
            );
            Some(volume)
        };
        if let Some(volume_path) = &volume {
            let volume_root = IndexRoot {
                path: drive.to_path_buf(),
                identity: crate::catalog::current_root_identity(drive)
                    .context("Index volume root cannot be listed")?,
                volume: Some(volume_path.clone()),
            };
            ensure!(
                !has_permanent_system_ancestor(&volume_root, &path)?,
                "Permanent system areas cannot be indexed"
            );
        }
        let identity = crate::catalog::current_root_identity(&path)
            .context("Index source cannot be listed")?;
        Ok(IndexRoot {
            path,
            identity,
            volume,
        })
    }
    fn has_permanent_system_ancestor(root: &IndexRoot, path: &Path) -> Result<bool> {
        if !within_path(path, &root.path) {
            return Ok(false);
        }
        let mut current = root.path.clone();
        for (depth, component) in path
            .components()
            .skip(root.path.components().count())
            .enumerate()
        {
            let std::path::Component::Normal(name) = component else {
                return Ok(true);
            };
            current.push(name);
            let metadata = fs::symlink_metadata(crate::long_path::to_fs(&current))?;
            if depth == 0 && super::permanent_system_entry(root, &name.to_string_lossy(), &metadata)
            {
                return Ok(true);
            }
            if crate::scan::is_link_or_reparse(&metadata) && current != path {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn frugal_ancestry(path: &Path) -> Result<()> {
        for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            ensure!(
                crate::catalog::current_root_identity(ancestor).is_some(),
                "Index directory ancestry unavailable"
            );
        }
        Ok(())
    }
    pub fn fixed_roots() -> Vec<IndexRoot> {
        let mut volumes = BTreeSet::new();
        crate::drives::list_drives()
            .into_iter()
            .filter_map(|path| {
                let native = wide(&path);
                // NUL-terminated drive root owned through this call. DRIVE_FIXED=3.
                if unsafe { GetDriveTypeW(PCWSTR(native.as_ptr())) } != 3 {
                    return None;
                }
                let location = crate::drives::VolumeLocation::capture(&path).ok()?;
                let volume = location.volume_device();
                if !confirmed_internal(&volume) {
                    return None;
                }
                // Exclude SUBST and non-mounted aliases.
                if !location.mounted_paths().ok()?.iter().any(|p| p == &path)
                    || !volumes.insert(volume.clone())
                {
                    return None;
                }
                let identity = crate::catalog::current_root_identity(&path)?;
                Some(IndexRoot {
                    path,
                    identity,
                    volume: Some(volume),
                })
            })
            .collect()
    }

    pub fn single_cache_file(path: &Path) -> Result<bool> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
                FILE_SHARE_WRITE, GetFileInformationByHandle,
            },
        };
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(crate::long_path::to_fs(path))?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // This file handle and output buffer are owned by the caller.
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }?;
        Ok(info.nNumberOfLinks == 1 && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
    }

    pub fn local_cache_available(path: &Path) -> Result<u64> {
        // Never use redirected (including junction) app-data storage.
        for ancestor in path.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            ensure!(
                crate::catalog::current_root_identity(ancestor).is_some(),
                "Index directory ancestry unavailable"
            );
        }
        let drive = path
            .ancestors()
            .last()
            .filter(|p| !p.as_os_str().is_empty())
            .context("Index cache is not on a local drive")?;
        let root = wide(drive);
        ensure!(
            unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } == 3,
            "Index cache requires a fixed local disk"
        );
        let path = wide(&crate::long_path::to_fs(path));
        let mut available = 0;
        // Valid UTF-16 path and output for bytes available to this user.
        unsafe { GetDiskFreeSpaceExW(PCWSTR(path.as_ptr()), Some(&mut available), None, None) }?;
        Ok(available)
    }

    /// Lower this dedicated worker's I/O and CPU scheduling priority before
    /// touching a volume. Dropping it restores priority on the same thread.
    pub struct Background(std::marker::PhantomData<std::rc::Rc<()>>);
    impl Background {
        pub fn begin() -> Result<Self> {
            // The pseudo-handle always denotes the calling worker thread.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) }?;
            Ok(Self(std::marker::PhantomData))
        }
    }
    impl Drop for Background {
        fn drop(&mut self) {
            // The guard is not Send; end on the original thread.
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
        }
    }
}
#[cfg(windows)]
pub use windows_io::{
    Background, explicit_root, fixed_roots, local_cache_available, single_cache_file,
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_scope_requires_a_literal_absolute_drive_or_share() {
        for approved in [
            r"F:\",
            r"F:\folder",
            r"\\host\share",
            r"\\host\share\directory",
        ] {
            assert!(explicit_path(approved).is_some(), "{approved}");
        }
        for rejected in [
            r"F:",
            r"\Windows",
            r"\\.\PhysicalDrive0",
            r"\\?\C:\Windows",
            r"F:\..\x",
            r"\\host",
            r"x",
            r"C:\a:stream",
        ] {
            assert!(explicit_path(rejected).is_none(), "{rejected}");
        }
    }

    #[test]
    fn registered_directory_stays_on_its_verified_drive() {
        // Native platform paths exercise component containment. A different
        // drive/alias or nested volume mount must not be accepted.
        let root = tempfile::tempdir().unwrap();
        let drive = root.path().join("drive");
        let child = drive.join("ordinary/folder");
        assert!(mounted_drive_contains(&drive, &drive, &child));
        assert!(!mounted_drive_contains(
            &root.path().join("alias"),
            &drive,
            &child
        ));
        assert!(!mounted_drive_contains(
            &drive.join("mounted"),
            &drive,
            &child
        ));
        assert!(!mounted_drive_contains(
            &drive,
            &drive,
            &root.path().join("drive-other")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn explicit_registration_accepts_a_normal_folder_on_direct_mount() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = explicit_root(dir.path().to_str().context("Non-Unicode test path")?)?;
        assert!(root.current());
        assert!(within_path(&root.path, dir.path()) && within_path(dir.path(), &root.path));
        Ok(())
    }

    #[test]
    fn index_walker_keeps_reparse_entries_but_never_descends_them() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("visible"))?;
        fs::write(temp.path().join("visible/test.txt"), "body not indexed")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("visible", temp.path().join("alias"))?;
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let mut seen = Vec::new();
        let summary = walk(
            &root,
            &Exclusions::default(),
            || true,
            |entry| {
                seen.push((entry.relative, entry.kind));
                Ok(())
            },
        )?;
        seen.sort_by(|left, right| left.0.cmp(&right.0));
        #[cfg(unix)]
        assert_eq!(
            seen,
            [
                ("alias".to_owned(), EntryKind::Symlink),
                ("visible".to_owned(), EntryKind::Dir),
                ("visible/test.txt".to_owned(), EntryKind::File),
            ]
        );
        #[cfg(not(unix))]
        assert_eq!(
            seen,
            [
                ("visible".to_owned(), EntryKind::Dir),
                ("visible/test.txt".to_owned(), EntryKind::File),
            ]
        );
        assert_eq!(summary.observed, seen.len() as u64);
        Ok(())
    }

    #[test]
    fn explicit_scoped_walk_unlocks_its_default_but_keeps_nested_defaults_and_hard_masks()
    -> Result<()> {
        let temp = tempfile::tempdir()?;
        let selected = temp.path().join("private-cache");
        fs::create_dir_all(selected.join("nested-cache"))?;
        fs::write(selected.join("ordinary.txt"), "metadata only")?;
        fs::write(selected.join("nested-cache/hidden.txt"), "metadata only")?;
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let nested = selected.join("nested-cache");
        let policy =
            Exclusions::new(Vec::new(), true).with_defaults(vec![selected.clone(), nested.clone()]);
        assert!(policy.is_pruned(&root, &selected));
        assert!(policy.allows_scope(&root, &selected));
        let mut seen = Vec::new();
        walk_scoped(
            &root,
            &selected,
            true,
            &policy,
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
                "private-cache",
                "private-cache/nested-cache",
                "private-cache/ordinary.txt"
            ]
        );
        let masked =
            Exclusions::new(vec![selected.clone()], true).with_defaults(vec![selected.clone()]);
        assert!(!masked.allows_scope(&root, &selected));
        assert!(masked.is_pruned(&root, &selected));
        Ok(())
    }

    #[test]
    fn changed_walk_is_confined_and_missing_paths_are_empty() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::create_dir(temp.path().join("scope"))?;
        fs::write(temp.path().join("scope/inside"), "indexed")?;
        fs::write(temp.path().join("sibling"), "not in scope")?;
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let mut seen = Vec::new();
        walk_change(
            &root,
            "scope",
            &Exclusions::default(),
            || true,
            |entry| {
                seen.push(entry.relative);
                Ok(())
            },
        )?;
        seen.sort();
        assert_eq!(seen, ["scope", "scope/inside"]);

        let summary = walk_change(
            &root,
            "removed/child",
            &Exclusions::default(),
            || true,
            |_| unreachable!(),
        )?;
        assert_eq!(summary.inaccessible, 0);
        assert_eq!(summary.observed, 0);
        Ok(())
    }
    #[test]
    fn automatic_exclusion_notifications_skip_descendants_not_ambiguous_leaf_files() {
        let root = Path::new("root");
        let cache = root.join("profile/.cache");
        let exclusions = Exclusions::new(vec![cache.clone()], true);
        let journal = notices::Notices::default();
        let before = journal.lease();
        record_notification_paths(
            &journal,
            root,
            &exclusions,
            vec![
                root.join("project/NODE_MODULES/pkg/a.txt"),
                root.join("project/.git/objects/entry"),
                root.join("project/__pycache__/bytecode"),
                cache.join("a"),
                cache.join("x".repeat(4_200)),
            ],
        );
        assert!(before.current());
        record_notification_paths(
            &journal,
            root,
            &exclusions,
            vec![
                root.join("project/.git"), // possible regular file
                root.join("project/node_modules_backup/a"),
            ],
        );
        assert!(!before.current());
        assert_eq!(
            journal.drain().unwrap().1,
            [
                root.join("project/.git"),
                root.join("project/node_modules_backup/a"),
            ]
            .into_iter()
            .collect()
        );
        // Explicit roots still respect manual exclusions, but skip no generic
        // names. An ambiguous path retires the complete lease.
        let journal = notices::Notices::default();
        let explicit = Exclusions::new(vec![cache], false);
        record_notification_paths(
            &journal,
            root,
            &explicit,
            vec![
                root.join("project/.git/objects/entry"),
                root.join("profile/.cache/a"),
            ],
        );
        assert_eq!(
            journal.drain().unwrap().1,
            [root.join("project/.git/objects/entry"),]
                .into_iter()
                .collect()
        );
        record_notification_paths(&journal, root, &explicit, vec![PathBuf::from("outside")]);
        assert!(!journal.lease().current());
        assert!(journal.drain().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn index_file_callback_can_rename_after_batch_verification() -> Result<()> {
        let temp = tempfile::tempdir()?;
        fs::write(temp.path().join("first.txt"), "first")?;
        fs::write(temp.path().join("second.txt"), "second")?;
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let mut renamed = false;
        walk(
            &root,
            &Exclusions::default(),
            || true,
            |entry| {
                if !renamed && entry.kind == EntryKind::File {
                    fs::rename(
                        temp.path().join(&entry.relative),
                        temp.path().join("renamed.txt"),
                    )?;
                    renamed = true;
                }
                Ok(())
            },
        )?;
        assert!(renamed);
        assert!(temp.path().join("renamed.txt").exists());
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn index_file_batch_honors_exclusions_for_every_sibling() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for index in 0..16 {
            fs::write(temp.path().join(format!("file-{index:02}.txt")), "indexed")?;
        }
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let excluded: Vec<_> = (1..16)
            .step_by(2)
            .map(|index| temp.path().join(format!("file-{index:02}.txt")))
            .collect();
        let mut seen = Vec::new();
        walk(
            &root,
            &Exclusions::new(excluded, false),
            || true,
            |entry| {
                seen.push(entry.relative);
                Ok(())
            },
        )?;
        seen.sort();
        let expected: Vec<_> = (0..16)
            .step_by(2)
            .map(|index| format!("file-{index:02}.txt"))
            .collect();
        assert_eq!(seen, expected);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn index_batch_mixes_files_and_directories_and_descends() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for index in 0..70 {
            let directory = temp.path().join(format!("dir-{index:02}"));
            fs::create_dir(&directory)?;
            fs::write(directory.join("child.txt"), "indexed")?;
            fs::write(temp.path().join(format!("file-{index:02}.txt")), "indexed")?;
        }
        let root = IndexRoot {
            path: temp.path().to_owned(),
            identity: crate::catalog::current_root_identity(temp.path()).unwrap(),
            volume: None,
        };
        let mut seen = Vec::new();
        walk(
            &root,
            &Exclusions::new(vec![temp.path().join("dir-03")], false),
            || true,
            |entry| {
                seen.push(entry.relative);
                Ok(())
            },
        )?;
        assert!(seen.iter().any(|path| path == "file-00.txt"));
        assert_eq!(seen.len(), 70 + 69 + 69);
        assert!(seen.iter().any(|path| path == "dir-00/child.txt"));
        assert!(!seen.iter().any(|path| path.starts_with("dir-03")));
        Ok(())
    }
}
