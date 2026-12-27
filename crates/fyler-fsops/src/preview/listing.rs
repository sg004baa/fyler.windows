//! One-level read-only previews. Names are data, never extraction paths.
use super::{Document, Header, ReadPurpose, Syntax, TEXT, check_path, read_identity};
use crate::identity::capture_identity;
use anyhow::{Context, Result, ensure};
use fyler_core::undo::FileIdentity;
use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const MAX_ROWS: usize = 400;
const ZIP_CENTRAL_LIMIT: u64 = 16 * 1024 * 1024;
const ZIP_ENTRY_LIMIT: u64 = 100_000;

fn safe_display_name(name: &str) -> String {
    let mut rendered = String::with_capacity(name.len());
    for c in name.chars() {
        // A filename may never add a fake row, move the visual cursor, or
        // change the display direction of another name.
        if c.is_control()
            || matches!(c, '\\' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            rendered.extend(c.escape_default());
        } else {
            rendered.push(c);
        }
    }
    rendered
}

#[derive(Default)]
struct Names {
    rows: BTreeSet<(String, bool)>,
    partial: bool,
}

impl Names {
    fn push(&mut self, name: &str, directory: bool) -> bool {
        let name = safe_display_name(name);
        if self.rows.contains(&(name.clone(), directory)) {
            return true;
        }
        if self.rows.len() >= MAX_ROWS {
            self.partial = true;
            return false;
        }
        self.rows.insert((name, directory));
        true
    }

    fn finish(self, empty: &str) -> Document {
        let mut bytes = Vec::new();
        let mut partial = self.partial;
        // Bound the payload and never cut a name in the middle of its UTF-8
        // sequence. Directories are sorted first, then files.
        for directory in [true, false] {
            for (name, _) in self.rows.iter().filter(|(_, kind)| *kind == directory) {
                if bytes.len() + name.len() + 2 > TEXT {
                    partial = true;
                    break;
                }
                bytes.extend_from_slice(name.as_bytes());
                if directory {
                    bytes.push(b'/');
                }
                bytes.push(b'\n');
            }
        }
        if bytes.is_empty() {
            bytes.extend_from_slice(if partial {
                b"No previewable entries"
            } else {
                empty.as_bytes()
            });
        }
        Document {
            header: Header::Text {
                encoding: "UTF-8".into(),
                partial,
                syntax: Syntax::Plain,
            },
            data: bytes,
        }
    }
}

struct PinnedDirectory {
    // On Windows these handles do not share DELETE, pinning the exact
    // ordinary ancestor chain and preventing path replacement while reading.
    _handles: Vec<fs::File>,
    id: FileIdentity,
    modified: std::time::SystemTime,
}

fn pin_directory(path: &Path) -> Result<PinnedDirectory> {
    check_path(path, ReadPurpose::PreviewBytes)?;
    #[cfg(windows)]
    let handles = {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let mut handles = Vec::new();
        for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            let access = if ancestor == path {
                FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY
            } else {
                FILE_READ_ATTRIBUTES
            };
            let dir = fs::OpenOptions::new()
                .access_mode(access.0)
                .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
                .custom_flags(
                    (FILE_FLAG_BACKUP_SEMANTICS
                        | FILE_FLAG_OPEN_REPARSE_POINT
                        | FILE_FLAG_OPEN_NO_RECALL)
                        .0,
                )
                .open(crate::long_path::to_fs(ancestor))?;
            let metadata = dir.metadata()?;
            ensure!(metadata.is_dir() && metadata.file_attributes() & 0x0044_1400 == 0);
            handles.push(dir);
        }
        handles
    };
    #[cfg(not(windows))]
    let handles = vec![fs::File::open(path)?];

    let handle = handles.last().context("Missing directory handle")?;
    let metadata = handle.metadata()?;
    ensure!(metadata.is_dir());
    let id = read_identity(handle, path)?;
    check_path(path, ReadPurpose::PreviewBytes)?;
    ensure!(id == capture_identity(path)?);
    Ok(PinnedDirectory {
        _handles: handles,
        id,
        modified: metadata.modified()?,
    })
}

pub(super) fn directory(
    path: &Path,
    expected: Option<&FileIdentity>,
) -> Result<(FileIdentity, Document)> {
    let pinned = pin_directory(path)?;
    ensure!(
        expected.is_none_or(|id| *id == pinned.id),
        "Preview directory was replaced"
    );
    let mut names = Names::default();
    // read_dir proves list access under the current credentials, and returns
    // only direct children. No child is opened, followed, or read recursively.
    for (i, entry) in fs::read_dir(crate::long_path::to_fs(path))?
        .take(MAX_ROWS + 1)
        .enumerate()
    {
        if i == MAX_ROWS {
            names.partial = true;
            break;
        }
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        if !names.push(&name.to_string_lossy(), kind.is_dir() && !kind.is_symlink()) {
            break;
        }
    }
    // Fresh list permission + same pinned identity and modification time,
    // even if the original handle could survive an ACL change.
    let after = pin_directory(path)?;
    ensure!(
        after.id == pinned.id && after.modified == pinned.modified,
        "Preview directory changed"
    );
    Ok((pinned.id, names.finish("Empty directory")))
}

fn u16_at(bytes: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes(bytes[pos..pos + 2].try_into().expect("fixed ZIP field"))
}
fn u32_at(bytes: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(bytes[pos..pos + 4].try_into().expect("fixed ZIP field"))
}
fn u64_at(bytes: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes(bytes[pos..pos + 8].try_into().expect("fixed ZIP field"))
}

struct Central {
    offset: u64,
    end: u64,
    count: u64,
}

// A bounded EOCD/ZIP64 locator. Refuse multi-disk and inconsistent
// central directories. Never trust a declared allocation size or seek past
// the verified archive length. Compressed members are not touched.
fn central_directory(file: &mut (impl Read + Seek), len: u64) -> Result<Central> {
    ensure!(len >= 22, "Missing ZIP end record");
    let tail_len = len.min(22 + u16::MAX as u64) as usize;
    let base = len - tail_len as u64;
    file.seek(SeekFrom::Start(base))?;
    let mut tail = vec![0; tail_len];
    file.read_exact(&mut tail)?;
    let i = (0..=tail_len - 22)
        .rev()
        .find(|&i| {
            tail[i..].starts_with(b"PK\x05\x06")
                && i + 22 + u16_at(&tail, i + 20) as usize == tail_len
        })
        .context("Missing bounded ZIP end record")?;
    let eocd = &tail[i..];
    let eocd_start = base + i as u64;
    ensure!(u16_at(eocd, 4) == 0 && u16_at(eocd, 6) == 0);
    let count = u16_at(eocd, 10);
    ensure!(u16_at(eocd, 8) == count);
    let size = u32_at(eocd, 12);
    let offset = u32_at(eocd, 16);
    let (offset, size, count, directory_end) = if count == u16::MAX
        || size == u32::MAX
        || offset == u32::MAX
    {
        let locator_start = eocd_start
            .checked_sub(20)
            .context("Missing ZIP64 locator")?;
        file.seek(SeekFrom::Start(locator_start))?;
        let mut locator = [0; 20];
        file.read_exact(&mut locator)?;
        ensure!(
            locator.starts_with(b"PK\x06\x07")
                && u32_at(&locator, 4) == 0
                && u32_at(&locator, 16) == 1
        );
        let z64 = u64_at(&locator, 8);
        ensure!(z64.checked_add(56).is_some_and(|end| end <= locator_start));
        file.seek(SeekFrom::Start(z64))?;
        let mut end = [0; 56];
        file.read_exact(&mut end)?;
        ensure!(end.starts_with(b"PK\x06\x06"));
        let body_len = u64_at(&end, 4);
        ensure!(
            body_len >= 44
                && z64
                    .checked_add(12)
                    .and_then(|pos| pos.checked_add(body_len))
                    == Some(locator_start)
        );
        ensure!(
            u32_at(&end, 16) == 0 && u32_at(&end, 20) == 0 && u64_at(&end, 24) == u64_at(&end, 32)
        );
        (u64_at(&end, 48), u64_at(&end, 40), u64_at(&end, 32), z64)
    } else {
        (
            u64::from(offset),
            u64::from(size),
            u64::from(count),
            eocd_start,
        )
    };
    ensure!(
        size <= ZIP_CENTRAL_LIMIT && count <= ZIP_ENTRY_LIMIT,
        "ZIP directory exceeds preview limit"
    );
    ensure!(
        count.saturating_mul(46) <= size && offset.checked_add(size) == Some(directory_end),
        "Invalid ZIP central directory bounds"
    );
    Ok(Central {
        offset,
        end: directory_end,
        count,
    })
}

fn decoded_name(raw: &[u8], utf8: bool) -> Result<String> {
    if utf8 || std::str::from_utf8(raw).is_ok() {
        return Ok(std::str::from_utf8(raw)?.to_owned());
    }
    // ZIP legacy names use CP437. Windows has the system codec. Other
    // builds omit a non-Unicode name rather than invent an extraction path.
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::MultiByteToWideChar;
        let mut out = vec![0_u16; raw.len()];
        let n = unsafe { MultiByteToWideChar(437, Default::default(), raw, Some(&mut out)) };
        if n > 0 {
            return Ok(String::from_utf16(&out[..n as usize])?);
        }
    }
    anyhow::bail!("ZIP entry name encoding unavailable")
}

pub(super) fn archive(file: &mut (impl Read + Seek), len: u64) -> Result<Document> {
    let Central { offset, end, count } = central_directory(file, len)?;
    let mut names = Names::default();
    // Read the verified, bounded central span in one batch. Thousands of
    // members beneath a single root must not trigger thousands of small
    // reads/seeks on Windows. Payloads before the span remain untouched.
    let mut data = vec![0; usize::try_from(end - offset)?];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut data)?;
    let mut at = 0usize;
    let mut stopped_early = false;
    for _ in 0..count {
        let header = data
            .get(at..at.checked_add(46).context("ZIP header overflow")?)
            .context("Missing central directory header")?;
        ensure!(
            header.starts_with(b"PK\x01\x02"),
            "Invalid central directory header"
        );
        let name_len = u16_at(header, 28) as usize;
        let extra = u16_at(header, 30) as usize;
        let comment = u16_at(header, 32) as usize;
        let name_start = at + 46;
        let next = at
            .checked_add(46 + name_len + extra + comment)
            .context("ZIP central directory offset overflow")?;
        ensure!(next <= data.len());
        let raw = &data[name_start..name_start + name_len];
        at = next;

        let Ok(name) = decoded_name(raw, u16_at(header, 8) & (1 << 11) != 0) else {
            names.partial = true;
            continue;
        };
        // Only the top-level entry is exposed. Implicit directories (only
        // nested members in the central directory) appear once.
        let normalized = name.replace('\\', "/");
        let trimmed = normalized.trim_end_matches('/');
        if trimmed.is_empty()
            || trimmed.split('/').any(|part| {
                part.is_empty() || matches!(part, "." | "..") || part.contains([':', '\0'])
            })
        {
            names.partial = true;
            continue;
        }
        let (top, directory) = match trimmed.split_once('/') {
            Some((top, _)) => (top, true),
            None => (trimmed, normalized.ends_with('/')),
        };
        if !names.push(top, directory) {
            stopped_early = true;
            break;
        }
    }
    ensure!(
        stopped_early || at == data.len(),
        "ZIP directory count mismatch"
    );
    Ok(names.finish("Empty archive"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    #[test]
    fn names_do_not_inject_extra_lines_and_bound_rows() {
        let mut names = Names::default();
        assert!(names.push("one\ntwo", false));
        for i in 1..MAX_ROWS {
            assert!(names.push(&format!("row-{i}"), false));
        }
        assert!(!names.push("overflow", false));
        let doc = names.finish("empty");
        let text = std::str::from_utf8(&doc.data).unwrap();
        assert!(text.contains("one\\ntwo\n"));
        assert!(matches!(doc.header, Header::Text { partial: true, .. }));
        assert_eq!(text.lines().count(), MAX_ROWS);
    }

    #[test]
    fn raw_directory_count_reports_truncation() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        for i in 0..=MAX_ROWS {
            fs::write(fixture.path().join(format!("item-{i}")), b"")?;
        }
        let (_, doc) = directory(fixture.path(), None)?;
        assert!(matches!(doc.header, Header::Text { partial: true, .. }));
        assert_eq!(std::str::from_utf8(&doc.data)?.lines().count(), MAX_ROWS);
        Ok(())
    }

    #[test]
    fn invalid_names_do_not_excuse_a_bad_directory_count() -> Result<()> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("../untrusted", zip::write::SimpleFileOptions::default())?;
        writer.start_file("other.txt", zip::write::SimpleFileOptions::default())?;
        let mut data = writer.finish()?.into_inner();
        // Deliberately claim just one record while the directory still
        // contains two. The omitted invalid name cannot excuse the mismatch.
        let eocd = data.len() - 22;
        data[eocd + 8..eocd + 12].copy_from_slice(&[1, 0, 1, 0]);
        let len = data.len() as u64;
        assert!(archive(&mut Cursor::new(data), len).is_err());
        Ok(())
    }

    #[test]
    fn small_zip64_central_directory_is_supported_without_payload_reads() -> Result<()> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file("data.txt", zip::write::SimpleFileOptions::default())?;
        writer.write_all(b"ignored")?;
        let mut data = writer.finish()?.into_inner();
        // Convert the ordinary EOCD to its ZIP64 equivalent using a small
        // fixture; no gigantic or sparse file is needed.
        let eocd = data.split_off(data.len() - 22);
        let start = data.len() as u64;
        data.extend_from_slice(b"PK\x06\x06");
        data.extend_from_slice(&44_u64.to_le_bytes());
        data.extend_from_slice(&45_u16.to_le_bytes());
        data.extend_from_slice(&45_u16.to_le_bytes());
        data.extend_from_slice(&0_u32.to_le_bytes());
        data.extend_from_slice(&0_u32.to_le_bytes());
        data.extend_from_slice(&1_u64.to_le_bytes());
        data.extend_from_slice(&1_u64.to_le_bytes());
        data.extend_from_slice(&u64::from(u32_at(&eocd, 12)).to_le_bytes());
        data.extend_from_slice(&u64::from(u32_at(&eocd, 16)).to_le_bytes());
        data.extend_from_slice(b"PK\x06\x07");
        data.extend_from_slice(&0_u32.to_le_bytes());
        data.extend_from_slice(&start.to_le_bytes());
        data.extend_from_slice(&1_u32.to_le_bytes());
        let mut end = eocd;
        end[8..20].fill(0xff);
        data.extend_from_slice(&end);
        let len = data.len() as u64;
        assert_eq!(archive(&mut Cursor::new(data), len)?.data, b"data.txt\n");
        Ok(())
    }

    #[test]
    fn zip_reads_metadata_not_the_large_payload() -> Result<()> {
        struct Counted {
            inner: Cursor<Vec<u8>>,
            bytes: usize,
        }
        impl Read for Counted {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(out)?;
                self.bytes += n;
                Ok(n)
            }
        }
        impl Seek for Counted {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer.start_file(
            "nested/file.txt",
            zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored),
        )?;
        writer.write_all(&vec![0; 1024 * 1024])?;
        writer.start_file("root.txt", zip::write::SimpleFileOptions::default())?;
        writer.write_all(b"must not decode")?;
        let data = writer.finish()?.into_inner();
        let len = data.len() as u64;
        let mut counted = Counted {
            inner: Cursor::new(data),
            bytes: 0,
        };
        assert_eq!(archive(&mut counted, len)?.data, b"nested/\nroot.txt\n");
        assert!(counted.bytes < 70 * 1024, "read {} bytes", counted.bytes);

        // The central directory metadata must not allow an out-of-bounds seek.
        let broken = counted.inner.get_mut();
        let eocd = broken.len() - 22;
        broken[eocd + 12..eocd + 16].copy_from_slice(&(ZIP_CENTRAL_LIMIT as u32 + 1).to_le_bytes());
        assert!(archive(&mut counted, len).is_err());
        Ok(())
    }
}
