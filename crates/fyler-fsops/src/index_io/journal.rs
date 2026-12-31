//! Bounded, metadata-only catch-up from the NTFS USN change journal.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
};

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    },
    System::IO::DeviceIoControl,
};

use windows::Win32::System::Ioctl::{FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL};
const MAX_BYTES: usize = 64 * 1024;
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECORDS: usize = 100_000;
const REASONS: u32 = 0x0000_0100 // FILE_CREATE
    | 0x0000_0200 // FILE_DELETE
    | 0x0000_0400 // EA_CHANGE
    | 0x0000_0800 // SECURITY_CHANGE
    | 0x0000_1000 // RENAME_OLD_NAME
    | 0x0000_2000 // RENAME_NEW_NAME
    | 0x0000_8000 // BASIC_INFO_CHANGE
    | 0x0001_0000 // HARD_LINK_CHANGE
    | 0x0010_0000; // REPARSE_POINT_CHANGE

#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub id: u64,
    pub next: i64,
}

#[repr(C)]
#[derive(Default)]
struct JournalData {
    id: u64,
    first: i64,
    next: i64,
    lowest: i64,
    max: i64,
    maximum_size: u64,
    allocation_delta: u64,
}

#[repr(C)]
struct ReadData {
    start: i64,
    reason_mask: u32,
    return_only_on_close: u32,
    timeout: u64,
    bytes_to_wait_for: u64,
    id: u64,
    min_major: u16,
    max_major: u16,
}

fn volume_handle(root: &super::IndexRoot) -> Result<fs::File> {
    let volume_root = root
        .path
        .ancestors()
        .last()
        .context("missing volume root")?;
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(volume_root)
        .context("open NTFS volume root")
}

fn query(handle: HANDLE) -> Result<JournalData> {
    let mut data = JournalData::default();
    let mut got = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            (&mut data as *mut JournalData).cast(),
            std::mem::size_of::<JournalData>() as u32,
            &mut got,
            std::ptr::null_mut(),
        )
    };
    ensure!(
        ok != 0,
        "query NTFS USN journal: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        got as usize >= std::mem::size_of::<JournalData>(),
        "short USN journal query"
    );
    ensure!(
        data.id != 0 && data.lowest.max(data.first) <= data.next,
        "invalid USN journal bounds"
    );
    Ok(data)
}

pub fn checkpoint(root: &super::IndexRoot) -> Result<Cursor> {
    ensure!(root.current(), "index root identity changed");
    let handle = volume_handle(root)?;
    let data = query(handle.as_raw_handle() as HANDLE)?;
    ensure!(root.current(), "index root identity changed");
    Ok(Cursor {
        id: data.id,
        next: data.next,
    })
}

pub fn changes(
    root: &super::IndexRoot,
    from: Cursor,
    until: Cursor,
    permit: impl Fn() -> bool,
) -> Result<BTreeMap<u64, BTreeSet<u64>>> {
    ensure!(root.current(), "index root identity changed");
    ensure!(
        from.id == until.id && from.next >= 0 && until.next >= from.next,
        "invalid USN catch-up cursor"
    );
    let handle = volume_handle(root)?;
    let h = handle.as_raw_handle() as HANDLE;
    let before = query(h)?;
    ensure!(
        before.id == from.id
            && from.next >= before.lowest.max(before.first)
            && from.next <= before.next,
        "USN journal cursor is no longer valid"
    );
    ensure!(
        until.next <= before.next,
        "USN catch-up endpoint is in the future"
    );
    let mut changed = BTreeMap::new();
    let mut cursor = from.next;
    let mut count = 0usize;
    let mut total_bytes = 0usize;
    let mut output = vec![0u8; MAX_BYTES];
    while cursor < until.next {
        ensure!(permit(), "USN catch-up cancelled");
        ensure!(count < MAX_RECORDS, "USN catch-up record limit exceeded");
        let input = ReadData {
            start: cursor,
            reason_mask: REASONS,
            return_only_on_close: 0,
            timeout: 0,
            bytes_to_wait_for: 0,
            id: from.id,
            min_major: 2,
            max_major: 2,
        };
        let mut got = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                h,
                FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                (&input as *const ReadData).cast(),
                std::mem::size_of::<ReadData>() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut got,
                std::ptr::null_mut(),
            )
        };
        ensure!(
            ok != 0,
            "read NTFS USN journal: {}",
            std::io::Error::last_os_error()
        );
        ensure!(
            (got as usize) >= 8 && (got as usize) <= output.len(),
            "invalid USN read length"
        );
        total_bytes = total_bytes.saturating_add(got as usize);
        ensure!(
            total_bytes <= MAX_TOTAL_BYTES,
            "USN catch-up byte limit exceeded"
        );
        let next = i64::from_le_bytes(output[..8].try_into().unwrap());
        ensure!(next > cursor, "USN journal gap or invalid next cursor");
        parse_records(
            &output[8..got as usize],
            cursor,
            next,
            until.next,
            &mut changed,
            &mut count,
        )?;
        cursor = next;
    }
    let after = query(h)?;
    ensure!(
        after.id == from.id
            && from.next >= after.lowest.max(after.first)
            && until.next <= after.next,
        "USN journal changed or wrapped during catch-up"
    );
    ensure!(root.current(), "index root identity changed");
    Ok(changed)
}

fn parse_records(
    bytes: &[u8],
    from: i64,
    bound: i64,
    until: i64,
    out: &mut BTreeMap<u64, BTreeSet<u64>>,
    count: &mut usize,
) -> Result<()> {
    let mut offset = 0usize;
    let mut prior = from;
    while offset < bytes.len() {
        ensure!(bytes.len() - offset >= 8, "truncated USN record header");
        let length = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let major = u16::from_le_bytes(bytes[offset + 4..offset + 6].try_into().unwrap());
        let minor = u16::from_le_bytes(bytes[offset + 6..offset + 8].try_into().unwrap());
        ensure!(
            length >= 60
                && length.is_multiple_of(8)
                && offset
                    .checked_add(length)
                    .is_some_and(|end| end <= bytes.len()),
            "malformed USN record length"
        );
        ensure!(
            major == 2 && minor == 0,
            "unsupported USN record version {major}.{minor}"
        );
        let record = &bytes[offset..offset + length];
        let u64at = |at| u64::from_le_bytes(record[at..at + 8].try_into().unwrap());
        let i64at = |at| i64::from_le_bytes(record[at..at + 8].try_into().unwrap());
        let child = u64at(8);
        let usn = i64at(24);
        ensure!(
            usn >= prior && (offset == 0 || usn > prior) && usn <= bound,
            "USN records are out of range or unordered"
        );
        prior = usn;
        let reason = u32::from_le_bytes(record[40..44].try_into().unwrap());
        let parent = u64at(16);
        ensure!(child != 0 && parent != 0, "invalid USN file reference");
        if usn < until && reason & REASONS != 0 {
            out.entry(parent).or_default().insert(child);
        }
        *count += 1;
        ensure!(*count <= MAX_RECORDS, "USN catch-up record limit exceeded");
        offset += length;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(usn: i64, child: u64, parent: u64, reason: u32) -> Vec<u8> {
        let length = 64;
        let mut bytes = vec![0; length];
        bytes[0..4].copy_from_slice(&(length as u32).to_le_bytes());
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        bytes[8..16].copy_from_slice(&child.to_le_bytes());
        bytes[16..24].copy_from_slice(&parent.to_le_bytes());
        bytes[24..32].copy_from_slice(&usn.to_le_bytes());
        bytes[40..44].copy_from_slice(&reason.to_le_bytes());
        // The unprivileged journal may redact filename metadata to zero.
        bytes[56..58].copy_from_slice(&0u16.to_le_bytes());
        bytes[58..60].copy_from_slice(&0u16.to_le_bytes());
        bytes
    }

    #[test]
    fn parser_collects_frn_pairs_and_ignores_file_data_reasons() {
        let mut out = BTreeMap::new();
        let mut count = 0;
        let mut bytes = record(10, 100, 42, 0x100);
        bytes.extend(record(11, 101, 42, 0x1000));
        bytes.extend(record(12, 102, 42, 0x2000));
        bytes.extend(record(13, 103, 42, 0x200));
        bytes.extend(record(14, 104, 42, 0x1));
        parse_records(&bytes, 10, 14, 15, &mut out, &mut count).unwrap();
        assert_eq!(
            out,
            BTreeMap::from([(42, BTreeSet::from([100, 101, 102, 103]))])
        );
        assert_eq!(count, 5);
    }

    #[test]
    fn parser_rejects_truncation_and_unknown_versions_but_accepts_redacted_names() {
        let mut out = BTreeMap::new();
        let mut count = 0;
        assert!(parse_records(&[4, 0, 0, 0, 2, 0, 0, 0], 0, 1, 1, &mut out, &mut count).is_err());
        let mut unsupported = record(1, 100, 42, 0x100);
        unsupported[4..6].copy_from_slice(&3u16.to_le_bytes());
        assert!(parse_records(&unsupported, 0, 1, 1, &mut out, &mut count).is_err());
        let redacted = record(1, 100, 42, 0x100);
        parse_records(&redacted, 0, 1, 2, &mut out, &mut count).unwrap();
        assert_eq!(out, BTreeMap::from([(42, BTreeSet::from([100]))]));
    }

    #[test]
    #[ignore = "requires an active NTFS USN journal"]
    fn real_volume_checkpoint_and_changes_is_explicit_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let identity = crate::catalog::current_root_identity(path).unwrap();
        let volume = crate::drives::VolumeLocation::capture(path)
            .unwrap()
            .volume_device();
        let root = super::super::IndexRoot {
            path: path.to_path_buf(),
            identity,
            volume: Some(volume),
        };
        let parent_id = u64::try_from(root.identity.file).unwrap();
        let before = checkpoint(&root)
            .unwrap_or_else(|error| panic!("non-admin USN checkpoint failed: {error:#}"));
        let child = path.join("usn-catchup-fixture.txt");
        std::fs::write(&child, b"fixture").unwrap();
        let child_id =
            u64::try_from(crate::identity::capture_identity(&child).unwrap().file).unwrap();
        let until = checkpoint(&root).unwrap();
        let changes = changes(&root, before, until, || true)
            .unwrap_or_else(|error| panic!("non-admin USN changes failed: {error:#}"));
        assert!(
            changes
                .get(&parent_id)
                .is_some_and(|children| children.contains(&child_id))
        );
    }
}
