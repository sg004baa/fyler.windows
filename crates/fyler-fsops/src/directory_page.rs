use std::path::Path;

use anyhow::{Context, Result};

/// Whether `root` is on a directly mounted fixed NTFS volume.
pub(crate) fn fixed_ntfs(root: &Path) -> Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    use windows::core::PCWSTR;

    let root = crate::long_path::from_fs(root);
    let drive = root
        .ancestors()
        .last()
        .context("Index root has no drive root")?;
    let wide = drive
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    if unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) } != 3 {
        return Ok(false);
    }
    let mut filesystem = [0u16; 32];
    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut filesystem),
        )
    }
    .context("Unable to query index volume filesystem")?;
    Ok(filesystem
        .iter()
        .copied()
        .take_while(|&unit| unit != 0)
        .eq("NTFS".encode_utf16()))
}

use std::collections::{HashMap, HashSet};
use std::mem::{align_of, offset_of, size_of};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
static SHARED: LazyLock<Mutex<SharedPages>> = LazyLock::new(|| Mutex::new(SharedPages::default()));

use fyler_core::fileinfo::EntryMeta;
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, GetLastError};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    FILE_ID_EXTD_DIR_INFO, FileIdExtdDirectoryInfo, FileIdExtdDirectoryRestartInfo,
    GetFileInformationByHandleEx,
};
const MAX_SHARED_BYTES: usize = 8 * 1024 * 1024;
const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
static NEXT_SCAN: AtomicU64 = AtomicU64::new(1);

pub(crate) const BUFFER_WORDS: usize = 64 * 1024 / size_of::<u64>();

#[derive(Clone, Copy)]
pub(crate) enum PageEvent<'a> {
    Entry(&'a [u16], &'a FILE_ID_EXTD_DIR_INFO),
    End,
}

#[derive(Default)]
struct SharedPages {
    scans: HashMap<u64, (String, u64, Arc<AtomicBool>)>,
    pages: HashMap<DirectoryKey, CachedPages>,
    bytes: usize,
    capturing: bool,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct DirectoryKey {
    path: String,
    volume: u64,
    file: u128,
    modified: Option<std::time::SystemTime>,
}

struct CachedPages {
    pages: Arc<Vec<Vec<u64>>>,
    consumers: HashSet<u64>,
    bytes: usize,
}

/// A live catalog/index scan eligible to reuse completed directories from
/// other scans whose roots overlap it.
pub(crate) struct ScanLease {
    id: u64,
    volume: u64,
    overlap: Arc<AtomicBool>,
    capture: bool,
}

impl ScanLease {
    pub(crate) fn begin(root: &Path, volume: u64) -> Self {
        let root = normalized_path(root);
        let id = NEXT_SCAN.fetch_add(1, Ordering::Relaxed);
        let overlap = Arc::new(AtomicBool::new(false));
        let mut shared = SHARED.lock().unwrap();
        for (other_root, other_volume, other_overlap) in shared.scans.values() {
            if *other_volume == volume && paths_overlap(&root, other_root) {
                overlap.store(true, Ordering::Relaxed);
                other_overlap.store(true, Ordering::Relaxed);
            }
        }
        shared
            .scans
            .insert(id, (root, volume, Arc::clone(&overlap)));
        drop(shared);
        Self {
            id,
            volume,
            overlap,
            capture: false,
        }
    }

    /// Visits one complete directory enumeration. A shared result is usable
    /// only by scans already live when its capture began.
    pub(crate) fn read_pages(
        &mut self,
        path: &Path,
        file: u128,
        modified: Option<std::time::SystemTime>,
        handle: &std::fs::File,
        buffer: &mut [u64],
        mut visit: impl FnMut(PageEvent<'_>) -> std::io::Result<bool>,
    ) -> std::io::Result<()> {
        let mut key = self.overlap.load(Ordering::Relaxed).then(|| DirectoryKey {
            path: normalized_path(path),
            volume: self.volume,
            file,
            modified,
        });
        if let Some(key) = key.as_ref()
            && let Some(pages) = take_cached(self.id, key)
        {
            for page in pages.iter() {
                let complete =
                    visit_records(page, |name, record| visit(PageEvent::Entry(name, record)))?;
                let keep_going = visit(PageEvent::End)?;
                if !complete || !keep_going {
                    break;
                }
            }
            return Ok(());
        }

        let mut consumers = key.as_ref().map_or_else(HashSet::new, |key| {
            eligible_consumers(self.id, self.volume, &key.path)
        });
        let capture = !consumers.is_empty() && reserve_capture();
        let mut captured = Vec::new();
        let mut captured_bytes = 0usize;
        if capture {
            self.capture = true;
        }
        let result = (|| {
            let mut restart = true;
            loop {
                let mut continued = true;
                let more = read_page(handle, restart, buffer, |name, record| {
                    let keep_going = visit(PageEvent::Entry(name, record))?;
                    continued &= keep_going;
                    Ok(keep_going)
                })?;
                if !continued {
                    visit(PageEvent::End)?;
                    return Ok(());
                }
                if !more {
                    if capture
                        && captured_bytes <= MAX_CAPTURE_BYTES
                        && let Some(key) = key.take()
                    {
                        publish(
                            key,
                            captured,
                            captured_bytes,
                            std::mem::take(&mut consumers),
                        );
                    }
                    return Ok(());
                }
                if capture {
                    let bytes = std::mem::size_of_val(buffer);
                    if captured_bytes.saturating_add(bytes) <= MAX_CAPTURE_BYTES {
                        captured.push(buffer.to_vec());
                        captured_bytes += bytes;
                    } else {
                        captured.clear();
                        captured_bytes = MAX_CAPTURE_BYTES + 1;
                    }
                }
                if !visit(PageEvent::End)? {
                    return Ok(());
                }
                restart = false;
            }
        })();
        if capture {
            self.capture = false;
            release_capture();
        }
        result
    }
}

impl Drop for ScanLease {
    fn drop(&mut self) {
        let mut shared = SHARED.lock().unwrap();
        shared.scans.remove(&self.id);
        let mut removed_bytes = 0;
        shared.pages.retain(|_, cached| {
            cached.consumers.remove(&self.id);
            if cached.consumers.is_empty() {
                removed_bytes += cached.bytes;
                false
            } else {
                true
            }
        });
        shared.bytes = shared.bytes.saturating_sub(removed_bytes);
        if self.capture {
            shared.capturing = false;
        }
        for (&id, (root, volume, overlap)) in &shared.scans {
            let has_overlap =
                shared
                    .scans
                    .iter()
                    .any(|(&other_id, (other_root, other_volume, _))| {
                        other_id != id && volume == other_volume && paths_overlap(root, other_root)
                    })
                    || shared
                        .pages
                        .values()
                        .any(|cached| cached.consumers.contains(&id));
            overlap.store(has_overlap, Ordering::Relaxed);
        }
    }
}

fn normalized_path(path: &Path) -> String {
    let path = path.to_string_lossy().replace('/', "\\").to_lowercase();
    let path = if let Some(unc) = path.strip_prefix("\\\\?\\unc\\") {
        format!("\\\\{unc}")
    } else if let Some(local) = path.strip_prefix("\\\\?\\") {
        local.to_owned()
    } else {
        path
    };
    path.trim_end_matches('\\').to_owned()
}

fn contains_path(parent: &str, child: &str) -> bool {
    child == parent
        || child
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('\\'))
}

fn paths_overlap(left: &str, right: &str) -> bool {
    contains_path(left, right) || contains_path(right, left)
}

fn eligible_consumers(id: u64, volume: u64, path: &str) -> HashSet<u64> {
    let shared = SHARED.lock().unwrap();
    shared
        .scans
        .iter()
        .filter_map(|(&consumer, (consumer_root, consumer_volume, _))| {
            (consumer != id && *consumer_volume == volume && contains_path(consumer_root, path))
                .then_some(consumer)
        })
        .collect()
}

fn reserve_capture() -> bool {
    let mut shared = SHARED.lock().unwrap();
    if shared.capturing {
        false
    } else {
        shared.capturing = true;
        true
    }
}

fn release_capture() {
    SHARED.lock().unwrap().capturing = false;
}

fn take_cached(id: u64, key: &DirectoryKey) -> Option<Arc<Vec<Vec<u64>>>> {
    let mut shared = SHARED.lock().unwrap();
    let cached = shared.pages.get_mut(key)?;
    if !cached.consumers.remove(&id) {
        return None;
    }
    let pages = Arc::clone(&cached.pages);
    if cached.consumers.is_empty() {
        let cached = shared
            .pages
            .remove(key)
            .expect("cached pages still present");
        shared.bytes = shared.bytes.saturating_sub(cached.bytes);
    }
    Some(pages)
}

fn publish(key: DirectoryKey, pages: Vec<Vec<u64>>, bytes: usize, consumers: HashSet<u64>) {
    if bytes > MAX_CAPTURE_BYTES || pages.is_empty() || consumers.is_empty() {
        return;
    }
    let mut shared = SHARED.lock().unwrap();
    let consumers = consumers
        .into_iter()
        .filter(|id| shared.scans.contains_key(id))
        .collect::<HashSet<_>>();
    if consumers.is_empty() {
        return;
    }
    if let Some(previous) = shared.pages.remove(&key) {
        shared.bytes = shared.bytes.saturating_sub(previous.bytes);
    }
    while shared.bytes.saturating_add(bytes) > MAX_SHARED_BYTES {
        let Some(evict) = shared.pages.keys().next().cloned() else {
            return;
        };
        if let Some(removed) = shared.pages.remove(&evict) {
            shared.bytes = shared.bytes.saturating_sub(removed.bytes);
        }
    }
    shared.bytes += bytes;
    shared.pages.insert(
        key,
        CachedPages {
            pages: Arc::new(pages),
            consumers,
            bytes,
        },
    );
}

/// Reads and visits one page of extended directory entries.
///
/// Returns `true` after visiting the whole page, and `false` when the visitor
/// stops or the directory has no more pages.
pub(crate) fn read_page(
    handle: &std::fs::File,
    restart: bool,
    buffer: &mut [u64],
    visit: impl FnMut(&[u16], &FILE_ID_EXTD_DIR_INFO) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    let bytes = std::mem::size_of_val(buffer);
    // SAFETY: handle is a live borrowed File and buffer is writable for `bytes`.
    let succeeded = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle() as _,
            if restart {
                FileIdExtdDirectoryRestartInfo
            } else {
                FileIdExtdDirectoryInfo
            },
            buffer.as_mut_ptr().cast(),
            u32::try_from(bytes).expect("directory buffer fits in u32"),
        )
    };
    if succeeded == 0 {
        // SAFETY: GetLastError has no preconditions.
        let error = unsafe { GetLastError() };
        if error == ERROR_NO_MORE_FILES {
            return Ok(false);
        }
        return Err(std::io::Error::from_raw_os_error(error as i32));
    }

    visit_records(buffer, visit)
}

fn visit_records(
    buffer: &[u64],
    mut visit: impl FnMut(&[u16], &FILE_ID_EXTD_DIR_INFO) -> std::io::Result<bool>,
) -> std::io::Result<bool> {
    let bytes = std::mem::size_of_val(buffer);
    let base = buffer.as_ptr().cast::<u8>();
    let mut offset = 0usize;

    loop {
        let header_end = offset
            .checked_add(size_of::<FILE_ID_EXTD_DIR_INFO>())
            .filter(|end| *end <= bytes)
            .ok_or_else(invalid_data)?;
        // SAFETY: the fixed header is within the initialized buffer; read_unaligned
        // does not require the entry address to satisfy the struct alignment.
        let entry = unsafe {
            base.add(offset)
                .cast::<FILE_ID_EXTD_DIR_INFO>()
                .read_unaligned()
        };
        let name_length = entry.FileNameLength as usize;
        let name_start = offset
            .checked_add(offset_of!(FILE_ID_EXTD_DIR_INFO, FileName))
            .ok_or_else(invalid_data)?;
        let name_end = name_start
            .checked_add(name_length)
            .ok_or_else(invalid_data)?;

        let next = entry.NextEntryOffset as usize;
        let record_end = if next == 0 {
            bytes
        } else {
            let end = offset.checked_add(next).ok_or_else(invalid_data)?;
            if next < size_of::<FILE_ID_EXTD_DIR_INFO>()
                || !next.is_multiple_of(align_of::<FILE_ID_EXTD_DIR_INFO>())
                || end > bytes
            {
                return Err(invalid_data());
            }
            end
        };
        if name_length == 0
            || !name_length.is_multiple_of(size_of::<u16>())
            || !name_start.is_multiple_of(align_of::<u16>())
            || name_end > record_end
            || header_end > record_end
        {
            return Err(invalid_data());
        }

        // SAFETY: name_start is u16-aligned and name_end is within this initialized record.
        let name = unsafe {
            std::slice::from_raw_parts(
                base.add(name_start).cast::<u16>(),
                name_length / size_of::<u16>(),
            )
        };
        if name != [b'.' as u16] && name != [b'.' as u16, b'.' as u16] && !visit(name, &entry)? {
            return Ok(false);
        }
        if next == 0 {
            return Ok(true);
        }
        offset = record_end;
    }
}

fn invalid_data() -> std::io::Error {
    std::io::Error::from(std::io::ErrorKind::InvalidData)
}

pub(crate) fn file_meta(record: &FILE_ID_EXTD_DIR_INFO) -> EntryMeta {
    const WINDOWS_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let file_time = |ticks: i64| {
        let ticks = u64::try_from(ticks).ok()?;
        let distance = ticks.abs_diff(WINDOWS_EPOCH_TICKS);
        let duration =
            std::time::Duration::new(distance / 10_000_000, (distance % 10_000_000) as u32 * 100);
        if ticks >= WINDOWS_EPOCH_TICKS {
            std::time::UNIX_EPOCH.checked_add(duration)
        } else {
            std::time::UNIX_EPOCH.checked_sub(duration)
        }
    };
    let attributes = record.FileAttributes;
    EntryMeta {
        created: file_time(record.CreationTime),
        accessed: file_time(record.LastAccessTime),
        hidden: record.FileName[0] == u16::from(b'.') || attributes & FILE_ATTRIBUTE_HIDDEN != 0,
        readonly: attributes & FILE_ATTRIBUTE_READONLY != 0,
        system: Some(attributes & FILE_ATTRIBUTE_SYSTEM != 0),
        size: Some(record.EndOfFile as u64),
        modified: file_time(record.LastWriteTime),
        is_placeholder: attributes
            & (FILE_ATTRIBUTE_OFFLINE
                | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
                | crate::onedrive::FILE_ATTRIBUTE_RECALL_ON_OPEN)
            != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name_length: u32, next: u32) -> Vec<u64> {
        let mut buffer = vec![0u64; BUFFER_WORDS];
        let base = buffer.as_mut_ptr().cast::<u8>();
        // SAFETY: both writes target fields inside the allocated test buffer.
        unsafe {
            base.cast::<u32>()
                .add(offset_of!(FILE_ID_EXTD_DIR_INFO, NextEntryOffset) / size_of::<u32>())
                .write_unaligned(next);
            base.add(offset_of!(FILE_ID_EXTD_DIR_INFO, FileNameLength))
                .cast::<u32>()
                .write_unaligned(name_length);
        }
        buffer
    }

    #[test]
    fn rejects_misaligned_or_short_next_offsets() {
        for next in [1, (size_of::<FILE_ID_EXTD_DIR_INFO>() - 1) as u32] {
            let buffer = record(2, next);
            assert_eq!(
                visit_records(&buffer, |_, _| Ok(true)).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn rejects_name_overlapping_next_record() {
        let next = size_of::<FILE_ID_EXTD_DIR_INFO>();
        let name_start = offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
        let buffer = record((next - name_start + 2) as u32, next as u32);
        assert_eq!(
            visit_records(&buffer, |_, _| Ok(true)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_odd_name_lengths_and_truncated_headers() {
        let odd = record(1, 0);
        assert_eq!(
            visit_records(&odd, |_, _| Ok(true)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        let truncated = vec![0u64; (size_of::<FILE_ID_EXTD_DIR_INFO>() - 1) / size_of::<u64>()];
        assert_eq!(
            visit_records(&truncated, |_, _| Ok(true))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }
    fn test_root(label: &str) -> std::path::PathBuf {
        let id = NEXT_SCAN.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("fyler-shared-{label}-{id}"))
    }

    fn cache_key(path: &Path, file: u128) -> DirectoryKey {
        DirectoryKey {
            path: normalized_path(path),
            volume: 0xfeed,
            file,
            modified: Some(std::time::UNIX_EPOCH),
        }
    }

    #[test]
    fn pages_only_reach_scans_live_and_overlapping_at_publication() {
        let root = test_root("parent");
        let child_path = root.join("child");
        let parent = ScanLease::begin(&root, 0xfeed);
        let child = ScanLease::begin(&child_path, 0xfeed);
        let key = cache_key(&child_path, 42);
        let consumers = eligible_consumers(parent.id, 0xfeed, &key.path);
        assert!(consumers.contains(&child.id));
        publish(
            key.clone(),
            vec![vec![0; BUFFER_WORDS]],
            std::mem::size_of::<u64>() * BUFFER_WORDS,
            consumers,
        );

        let late = ScanLease::begin(&child_path, 0xfeed);
        assert!(take_cached(late.id, &key).is_none());
        assert!(take_cached(child.id, &key).is_some());
        assert!(take_cached(child.id, &cache_key(&child_path, 43)).is_none());
    }

    #[test]
    fn dropping_the_last_consumer_releases_completed_pages() {
        let root = test_root("drop");
        let child_path = root.join("child");
        let producer = ScanLease::begin(&root, 0xfeed);
        let consumer = ScanLease::begin(&child_path, 0xfeed);
        let consumer_id = consumer.id;
        let key = cache_key(&child_path, 84);
        let consumers = eligible_consumers(producer.id, 0xfeed, &key.path);
        publish(
            key.clone(),
            vec![vec![0; BUFFER_WORDS]],
            std::mem::size_of::<u64>() * BUFFER_WORDS,
            consumers,
        );
        drop(consumer);
        assert!(take_cached(consumer_id, &key).is_none());
    }

    #[test]
    fn disjoint_roots_and_oversized_pages_are_not_cached() {
        let producer_root = test_root("left");
        let producer = ScanLease::begin(&producer_root, 0xfeed);
        let other = ScanLease::begin(&test_root("right"), 0xfeed);
        let path = producer_root.join("child");
        assert!(eligible_consumers(producer.id, 0xfeed, &normalized_path(&path)).is_empty());

        let key = cache_key(&path, 85);
        publish(
            key.clone(),
            vec![vec![0; BUFFER_WORDS]],
            MAX_CAPTURE_BYTES + 1,
            HashSet::from([other.id]),
        );
        assert!(take_cached(other.id, &key).is_none());
    }
}
