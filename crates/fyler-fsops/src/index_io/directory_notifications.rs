//! Filename-index notifications only. Windows' generic notify backend mixes
//! data/last-write notifications with security and attribute changes in
//! Modify(Any); choose the underlying native filter instead.
use std::path::{Path, PathBuf};

/// FILE_NOTIFY_INFORMATION is a 12-byte header followed by UTF-16 bytes.
/// Never cast a variable-length record or trust an offset from the OS.
fn decode(root: &Path, bytes: &[u8]) -> Result<Vec<PathBuf>, &'static str> {
    if bytes.is_empty() {
        return Err("Windows directory notification overflow");
    }
    let mut result = Vec::new();
    let mut rest = bytes;
    loop {
        let header = rest.get(..12).ok_or("short directory notification")?;
        let dword = |offset| u32::from_le_bytes(header[offset..offset + 4].try_into().unwrap());
        let next = dword(0) as usize;
        let action = dword(4);
        let len = dword(8) as usize;
        // ADDED, REMOVED, MODIFIED, RENAMED_OLD_NAME, RENAMED_NEW_NAME.
        if !(1..=5).contains(&action) || len == 0 || !len.is_multiple_of(2) {
            return Err("unknown directory notification action or name length");
        }
        let end = 12usize
            .checked_add(len)
            .ok_or("notification length overflow")?;
        let name = rest.get(12..end).ok_or("truncated notification name")?;
        let units = name
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>();
        let relative = String::from_utf16(&units).map_err(|_| "unknown notification name")?;
        if relative.contains('/') {
            return Err("unexpected directory notification separator");
        }
        let relative = relative.replace('\\', "/");
        if !super::safe_relative(&relative) {
            return Err("unusable directory notification name");
        }
        let path = relative
            .split('/')
            .fold(root.to_owned(), |path, part| path.join(part));
        result.push(path);
        if next == 0 {
            if rest.len() - end >= 4 {
                return Err("unexpected trailing directory notification bytes");
            }
            break;
        }
        if next < end || !next.is_multiple_of(4) || next >= rest.len() {
            return Err("invalid directory notification offset");
        }
        rest = &rest[next..];
    }
    Ok(result)
}

#[cfg(windows)]
pub(super) use native::NativeWatcher;

#[cfg(windows)]
mod native {
    use super::decode;
    use crate::index_io::{Exclusions, IndexRoot, notices::Notices, record_notification_paths};
    use anyhow::{Context, Result, ensure};
    use std::{
        fs::{File, OpenOptions},
        os::windows::{
            fs::OpenOptionsExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
            FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_SECURITY,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            ReadDirectoryChangesW,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects},
        },
    };

    // FILE_ACTION_MODIFIED can now only be a security descriptor or file
    // attribute change (e.g. placeholder/reparse eligibility), not routine
    // content or last-write events. An archive-bit transition can still cause
    // a single-file refresh, and directory ACL/attribute changes refresh its
    // entire subtree. Never broaden the filter to LAST_WRITE or SIZE.
    const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SECURITY
        | FILE_NOTIFY_CHANGE_ATTRIBUTES;
    // DWORD aligned and no larger than 64 KiB, also valid for network scopes.
    const WORDS: usize = 64 * 1024 / 4;
    // At most 26 drive letters + 16 explicit registrations per index. A
    // process-wide budget leaves room for several indexes and replacements
    // while ensuring failed network cancellation cannot spawn unbounded
    // detached threads retaining their pending OVERLAPPED allocations.
    const WATCHER_LIMIT: usize = 128;
    static WATCHERS: AtomicUsize = AtomicUsize::new(0);

    struct Slot;
    impl Slot {
        fn acquire() -> Result<Self> {
            let mut count = WATCHERS.load(Ordering::Acquire);
            loop {
                ensure!(
                    count < WATCHER_LIMIT,
                    "Index notification worker limit reached"
                );
                match WATCHERS.compare_exchange_weak(
                    count,
                    count + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(actual) => count = actual,
                }
            }
            Ok(Self)
        }
    }
    impl Drop for Slot {
        fn drop(&mut self) {
            WATCHERS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    // Also retire on a worker panic. A dead worker must not leave leases
    // healthy merely because it could not send an ordinary error.
    struct Retire(Arc<Notices>);
    impl Drop for Retire {
        fn drop(&mut self) {
            self.0.retire();
        }
    }

    fn handle(value: &impl AsRawHandle) -> HANDLE {
        value.as_raw_handle()
    }

    fn event() -> Result<OwnedHandle> {
        // Unnamed manual-reset event, never shared with another process.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        ensure!(
            !raw.is_null(),
            "Could not create directory notification event"
        );
        // The returned handle is uniquely owned.
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    /// A pending read must complete (including on error/shutdown) before
    /// either its buffer or OVERLAPPED is released.
    struct Pending<'a> {
        file: &'a File,
        // Raw pointer: the kernel may still be writing to this storage, so
        // do not create an exclusive Rust reference while I/O is pending.
        overlapped: *mut OVERLAPPED,
        active: bool,
    }
    impl Pending<'_> {
        fn complete(mut self) -> Result<usize> {
            let mut bytes = 0;
            let ok =
                unsafe { GetOverlappedResult(handle(self.file), self.overlapped, &mut bytes, 1) };
            let error = (ok == 0).then(std::io::Error::last_os_error);
            self.active = false;
            if let Some(error) = error {
                return Err(error).context("Directory notification completion failed");
            }
            Ok(bytes as usize)
        }
    }
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            if self.active {
                // Cancellation is not completion: always wait for the
                // specific OVERLAPPED. ERROR_NOT_FOUND can just mean it
                // already completed before cancellation.
                unsafe {
                    CancelIoEx(handle(self.file), self.overlapped);
                    let mut ignored = 0;
                    GetOverlappedResult(handle(self.file), self.overlapped, &mut ignored, 1);
                }
            }
        }
    }

    pub(in crate::index_io) struct NativeWatcher {
        stop: Arc<OwnedHandle>,
    }
    impl NativeWatcher {
        pub(in crate::index_io) fn start(
            root: &IndexRoot,
            excluded: Exclusions,
            journal: Arc<Notices>,
        ) -> Result<Self> {
            let slot = Slot::acquire()?;
            ensure!(root.current(), "Index watch root unavailable");
            let file = OpenOptions::new()
                .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .custom_flags(
                    FILE_FLAG_BACKUP_SEMANTICS
                        | FILE_FLAG_OVERLAPPED
                        | FILE_FLAG_OPEN_REPARSE_POINT
                        | FILE_FLAG_OPEN_NO_RECALL,
                )
                .open(crate::long_path::to_fs(&root.path))?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_dir() && !crate::scan::is_link_or_reparse(&metadata),
                "Index watch root is not an ordinary directory"
            );
            ensure!(
                crate::identity::capture_handle_identity(windows::Win32::Foundation::HANDLE(
                    file.as_raw_handle()
                ))? == root.identity,
                "Index watch root changed while opening"
            );
            let stop = Arc::new(event()?);
            let completed = event()?;
            let (started, ready) = mpsc::sync_channel(1);
            let cancel = stop.clone();
            let root = root.path.clone();
            thread::Builder::new()
                .name("fyler-index-notifications".into())
                .spawn(move || {
                    let _slot = slot;
                    let _retire = Retire(journal.clone());
                    let mut signal = Some(started);
                    let result = run(
                        &file,
                        &cancel,
                        &completed,
                        &root,
                        &excluded,
                        &journal,
                        &mut signal,
                    );
                    if result.is_err() {
                        journal.record(Err(
                            "Windows directory notification failed or continuity lost",
                        ));
                    }
                    if let Some(started) = signal {
                        let _ = started.send(result);
                    }
                })
                .context("Could not start index notification thread")?;
            // The first kernel notification request has to be queued before
            // the initial walk starts; a failed start never admits a lease.
            ready
                .recv()
                .context("Index notification thread exited before readiness")??;
            Ok(Self { stop })
        }
    }
    impl Drop for NativeWatcher {
        fn drop(&mut self) {
            // The thread keeps the stop event, completion event, directory
            // handle and storage alive until the pending read has completed.
            // Do not block the index worker on a disconnected network share.
            unsafe {
                SetEvent(handle(&*self.stop));
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn filename_filter_tracks_security_and_attributes_not_content() {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_NOTIFY_CHANGE_LAST_ACCESS, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        };
        assert_eq!(
            FILTER & FILE_NOTIFY_CHANGE_SECURITY,
            FILE_NOTIFY_CHANGE_SECURITY
        );
        assert_eq!(
            FILTER & FILE_NOTIFY_CHANGE_ATTRIBUTES,
            FILE_NOTIFY_CHANGE_ATTRIBUTES
        );
        assert_eq!(
            FILTER
                & (FILE_NOTIFY_CHANGE_LAST_ACCESS
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE),
            0
        );
    }

    fn run(
        file: &File,
        stop: &OwnedHandle,
        completed: &OwnedHandle,
        root: &Path,
        excluded: &Exclusions,
        journal: &Notices,
        started: &mut Option<mpsc::SyncSender<Result<()>>>,
    ) -> Result<()> {
        let handles = [handle(stop), handle(completed)];
        let mut buffer = vec![0u32; WORDS].into_boxed_slice();
        loop {
            ensure!(
                unsafe { ResetEvent(handle(completed)) } != 0,
                "Could not reset directory notification event"
            );
            let mut overlapped = OVERLAPPED {
                hEvent: handle(completed),
                ..Default::default()
            };
            // The allocation and OVERLAPPED remain stable until completion.
            let overlapped_ptr = std::ptr::addr_of_mut!(overlapped);
            let ok = unsafe {
                ReadDirectoryChangesW(
                    handle(file),
                    buffer.as_mut_ptr().cast(),
                    (WORDS * 4) as u32,
                    1,
                    FILTER,
                    std::ptr::null_mut(),
                    overlapped_ptr,
                    None,
                )
            };
            if ok == 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(error).context("Could not queue directory notification");
                }
            }
            let pending = Pending {
                file,
                overlapped: overlapped_ptr,
                active: true,
            };
            if let Some(started) = started.take()
                && started.send(Ok(())).is_err()
            {
                return Ok(()); // Pending cancels and waits on drop.
            }
            let wait = unsafe {
                WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE)
            };
            if wait == WAIT_OBJECT_0 {
                return Ok(()); // Pending cancels and waits on drop.
            }
            ensure!(
                wait == WAIT_OBJECT_0 + 1,
                "Directory notification wait failed"
            );
            let count = pending.complete()?;
            ensure!(
                count <= WORDS * 4,
                "Directory notification size exceeded buffer"
            );
            // The read has completed. The byte slice is within the initialized,
            // DWORD-aligned buffer and is consumed before another read queues.
            let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), count) };
            let paths = match decode(root, bytes) {
                Ok(paths) => paths,
                Err(reason) => {
                    journal.record(Err(reason));
                    return Err(anyhow::Error::msg(reason));
                }
            };
            record_notification_paths(journal, root, excluded, paths);
            if !journal.lease().current() {
                anyhow::bail!("Index notification path or journal became uncertain");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(action: u32, name: &str, has_next: bool) -> Vec<u8> {
        let name: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let end = 12 + name.len();
        let aligned = end.next_multiple_of(4);
        let mut bytes = Vec::new();
        bytes.extend((if has_next { aligned as u32 } else { 0 }).to_le_bytes());
        bytes.extend(action.to_le_bytes());
        bytes.extend((name.len() as u32).to_le_bytes());
        bytes.extend(name);
        bytes.resize(aligned, 0);
        bytes
    }

    #[test]
    fn name_and_modified_records_are_all_reconciled() {
        let mut bytes = record(1, "dir\\new.txt", true);
        bytes.extend(record(3, "dir", true));
        bytes.extend(record(4, "old", true));
        bytes.extend(record(5, "new", false));
        let root = Path::new("root");
        assert_eq!(
            decode(root, &bytes).unwrap(),
            ["dir/new.txt", "dir", "old", "new"].map(|p| root.join(p))
        );
    }

    #[test]
    fn overflow_malformed_or_outside_path_fail_closed() {
        let root = Path::new("root");
        assert!(decode(root, &[]).is_err());
        for name in [
            "",
            "..\\outside",
            "C:\\other",
            "\\absolute",
            "a/b",
            "a\\",
            "bad.",
        ] {
            assert!(decode(root, &record(3, name, false)).is_err(), "{name}");
        }
        assert!(decode(root, &record(9, "unknown", false)).is_err());
        let mut bytes = record(3, "name", false);
        bytes[0..4].copy_from_slice(&4u32.to_le_bytes());
        assert!(decode(root, &bytes).is_err());
        bytes[0..4].fill(0);
        bytes[8..12].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        assert!(decode(root, &bytes).is_err());
    }
}
