use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use memmap2::{Mmap, MmapOptions};

use super::{Leaf, decode_kind, decode_meta, encode_kind, encode_meta, id_bytes, safe_relative};
#[cfg(test)]
use fyler_core::fileinfo::EntryMeta;
use fyler_core::tree::EntryKind;

const MAGIC: &[u8; 8] = b"FYLPACK1";
const HEADER: usize = 40;
const HOT_RECORD: usize = 17;
const COLD_RECORD: usize = 69;
const VERSION: u32 = 1;

/// Immutable, validated view of one packed filename-index generation.
pub(super) struct Packed {
    map: Mmap,
    _file: File,
    count: usize,
    cold_start: usize,
    strings: std::ops::Range<usize>,
}

impl Packed {
    pub(super) fn write(
        path: &Path,
        generation: i64,
        leaves: impl Iterator<Item = Leaf>,
    ) -> Result<Self> {
        Self::write_merged(path, generation, leaves.map(Ok))
    }

    pub(super) fn write_merged(
        path: &Path,
        generation: i64,
        leaves: impl Iterator<Item = Result<Leaf>>,
    ) -> Result<Self> {
        ensure!(generation >= 0, "Invalid packed generation");
        let capacity = leaves.size_hint().0;
        let mut offsets = HashMap::<String, u32>::new();
        let mut strings = Vec::new();
        let mut hot = Vec::with_capacity(capacity.saturating_mul(HOT_RECORD));
        let mut cold = Vec::with_capacity(capacity.saturating_mul(COLD_RECORD));
        let mut previous = String::new();

        for leaf in leaves {
            let leaf = leaf?;
            ensure!(safe_relative(&leaf.relative), "Invalid packed path");
            ensure!(
                previous.is_empty() || previous.as_bytes() < leaf.relative.as_bytes(),
                "Packed paths must be sorted and unique"
            );
            previous.clear();
            previous.push_str(&leaf.relative);
            let split = leaf.relative.rfind('/').map(|index| index + 1).unwrap_or(0);
            let (prefix, name) = leaf.relative.split_at(split);
            let prefix_offset = intern(prefix, &mut offsets, &mut strings)?;
            let name_offset = intern(name, &mut offsets, &mut strings)?;
            let mut record = [0u8; HOT_RECORD];
            record[0..4].copy_from_slice(&prefix_offset.to_le_bytes());
            record[4..8].copy_from_slice(&(prefix.len() as u32).to_le_bytes());
            record[8..12].copy_from_slice(&name_offset.to_le_bytes());
            record[12..16].copy_from_slice(&(name.len() as u32).to_le_bytes());
            record[16] = encode_kind(leaf.kind) as u8;
            hot.extend_from_slice(&record);

            let mut metadata = [0u8; COLD_RECORD];
            metadata[..24].copy_from_slice(&id_bytes(&leaf.id));
            metadata[24..69].copy_from_slice(&encode_meta(leaf.meta));
            cold.extend_from_slice(&metadata);
        }
        let count = hot.len() / HOT_RECORD;
        ensure!(count <= u32::MAX as usize, "Packed index too large");
        let mut header = [0u8; HEADER];
        header[..8].copy_from_slice(MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        header[12..20].copy_from_slice(&generation.to_le_bytes());
        header[20..28].copy_from_slice(&(count as u64).to_le_bytes());
        header[28..36].copy_from_slice(&(strings.len() as u64).to_le_bytes());
        let mut checksum = crc32fast::Hasher::new();
        checksum.update(&header[..36]);
        checksum.update(&hot);
        checksum.update(&cold);
        checksum.update(&strings);
        header[36..40].copy_from_slice(&checksum.finalize().to_le_bytes());

        #[cfg(windows)]
        {
            let cache = path
                .parent()
                .context("Packed index path has no parent directory")?;
            let encoded_bytes = (HEADER as u64)
                .saturating_add(hot.len() as u64)
                .saturating_add(cold.len() as u64)
                .saturating_add(strings.len() as u64);
            let available = fyler_fsops::index_io::local_cache_available(cache)?;
            ensure_space(available, encoded_bytes)?;
        }

        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("Create packed index {}", path.display()))?;
        let result = (|| {
            let mut writer = BufWriter::new(file);
            writer.write_all(&header)?;
            writer.write_all(&hot)?;
            writer.write_all(&cold)?;
            writer.write_all(&strings)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            drop(writer);
            drop(offsets);
            Self::open_inner(path, generation, Some([&header, &hot, &cold, &strings]))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    pub(super) fn open(path: &Path, generation: i64) -> Result<Self> {
        Self::open_inner(path, generation, None)
    }

    fn open_inner(path: &Path, generation: i64, expected: Option<[&[u8]; 4]>) -> Result<Self> {
        ensure!(generation >= 0, "Invalid packed generation");
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .share_mode(0x1 | 0x4)
                .open(path)?
        };
        #[cfg(not(windows))]
        let file = File::open(path)?;
        // The cache owns immutable generation files. On Windows this handle denies new writers but allows deletion.
        let map = unsafe { MmapOptions::new().map(&file) }.context("Map packed index")?;
        let expected_matches = expected.is_some_and(|parts| {
            let mut offset = 0;
            parts.into_iter().all(|part| {
                let end = offset + part.len();
                let matches = map.get(offset..end) == Some(part);
                offset = end;
                matches
            }) && offset == map.len()
        });
        ensure!(
            expected.is_none() || expected_matches,
            "Packed index changed after write"
        );
        ensure!(
            map.len() >= HEADER && &map[..8] == MAGIC,
            "Invalid packed index header"
        );
        ensure!(
            u32::from_le_bytes(map[8..12].try_into()?) == VERSION,
            "Unsupported packed index version"
        );
        ensure!(
            i64::from_le_bytes(map[12..20].try_into()?) == generation,
            "Packed generation mismatch"
        );
        let count = usize::try_from(u64::from_le_bytes(map[20..28].try_into()?))?;
        let string_len = usize::try_from(u64::from_le_bytes(map[28..36].try_into()?))?;
        let hot_len = count
            .checked_mul(HOT_RECORD)
            .context("Packed hot records overflow")?;
        let cold_len = count
            .checked_mul(COLD_RECORD)
            .context("Packed cold records overflow")?;
        let cold_start = HEADER
            .checked_add(hot_len)
            .context("Packed size overflow")?;
        let strings_start = cold_start
            .checked_add(cold_len)
            .context("Packed size overflow")?;
        ensure!(
            strings_start.checked_add(string_len) == Some(map.len()),
            "Invalid packed index length"
        );
        if !expected_matches {
            let mut checksum = crc32fast::Hasher::new();
            checksum.update(&map[..36]);
            checksum.update(&map[HEADER..]);
            ensure!(
                checksum.finalize() == u32::from_le_bytes(map[36..40].try_into()?),
                "Packed index checksum mismatch"
            );
        }
        let strings = strings_start..map.len();
        if !expected_matches {
            // The string pool is validated once here. Its mapped bytes remain immutable for this view.
            let string_pool = std::str::from_utf8(&map[strings.clone()])
                .context("Invalid packed UTF-8 string table")?;
            let mut previous_prefix = "";
            let mut previous_name = "";
            for index in 0..count {
                let record = hot_record_at(&map, index);
                let prefix = string_at(string_pool, u32_at(record, 0), u32_at(record, 4))?;
                let name = string_at(string_pool, u32_at(record, 8), u32_at(record, 12))?;
                ensure!(
                    prefix == previous_prefix
                        || prefix.is_empty()
                        || (prefix.ends_with('/') && safe_relative(&prefix[..prefix.len() - 1])),
                    "Invalid packed directory prefix"
                );
                ensure!(
                    !name.is_empty() && !name.contains('/'),
                    "Invalid packed basename"
                );
                ensure!(
                    prefix
                        .len()
                        .checked_add(name.len())
                        .is_some_and(|len| len <= 32_768),
                    "Packed path is too long"
                );
                ensure!(safe_relative(name), "Invalid packed basename");
                let ordered = if prefix == previous_prefix {
                    name > previous_name
                } else {
                    prefix
                        .as_bytes()
                        .iter()
                        .chain(name.as_bytes())
                        .cmp(
                            previous_prefix
                                .as_bytes()
                                .iter()
                                .chain(previous_name.as_bytes()),
                        )
                        .is_gt()
                };
                ensure!(
                    index == 0 || ordered,
                    "Packed paths are not sorted and unique"
                );
                previous_prefix = prefix;
                previous_name = name;
                decode_kind(i64::from(record[16]))?;
            }
        }
        Ok(Self {
            map,
            _file: file,
            count,
            cold_start,
            strings,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.count
    }

    pub(super) fn parts(&self, index: usize) -> (&str, &str, EntryKind) {
        let record = self.hot_record(index);
        // `open` validated the immutable mapped pool before constructing this view.
        let pool = unsafe { std::str::from_utf8_unchecked(&self.map[self.strings.clone()]) };
        let prefix = string_at_validated(pool, u32_at(record, 0), u32_at(record, 4));
        let name = string_at_validated(pool, u32_at(record, 8), u32_at(record, 12));
        let kind = decode_kind(i64::from(record[16])).expect("validated");
        (prefix, name, kind)
    }

    pub(super) fn leaf(&self, index: usize) -> Result<Leaf> {
        let (prefix, name, kind) = self.parts(index);
        let mut relative = String::with_capacity(prefix.len() + name.len());
        relative.push_str(prefix);
        relative.push_str(name);
        let cold = self.cold_record(index);
        Ok(Leaf {
            relative,
            kind,
            id: super::parse_id(&cold[..24])?,
            meta: decode_meta(&cold[24..69])?,
        })
    }

    pub(super) fn file_id(&self, index: usize) -> u128 {
        u128::from_le_bytes(
            self.cold_record(index)[8..24]
                .try_into()
                .expect("validated"),
        )
    }

    fn hot_record(&self, index: usize) -> &[u8; HOT_RECORD] {
        assert!(index < self.count);
        hot_record_at(&self.map, index)
    }

    fn cold_record(&self, index: usize) -> &[u8] {
        assert!(index < self.count);
        let start = self.cold_start + index * COLD_RECORD;
        &self.map[start..start + COLD_RECORD]
    }
}

fn hot_record_at(map: &[u8], index: usize) -> &[u8; HOT_RECORD] {
    let start = HEADER + index * HOT_RECORD;
    map[start..start + HOT_RECORD]
        .try_into()
        .expect("fixed hot record")
}

fn intern(value: &str, offsets: &mut HashMap<String, u32>, strings: &mut Vec<u8>) -> Result<u32> {
    if let Some(offset) = offsets.get(value) {
        return Ok(*offset);
    }
    ensure!(
        strings
            .len()
            .checked_add(value.len())
            .is_some_and(|len| len <= u32::MAX as usize),
        "Packed string table too large"
    );
    let offset = strings.len() as u32;
    strings.extend_from_slice(value.as_bytes());
    offsets.insert(value.to_owned(), offset);
    Ok(offset)
}

fn u32_at(bytes: &[u8; HOT_RECORD], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn string_at<'a>(pool: &'a str, offset: u32, len: u32) -> Result<&'a str> {
    let start = offset as usize;
    let end = start
        .checked_add(len as usize)
        .context("Packed string length overflow")?;
    pool.get(start..end).context("Packed string outside table")
}

fn string_at_validated(pool: &str, offset: u32, len: u32) -> &str {
    let start = offset as usize;
    let end = start + len as usize;
    &pool[start..end]
}

fn ensure_space(available: u64, encoded_bytes: u64) -> io::Result<()> {
    if available < encoded_bytes.saturating_add(super::super::FREE_RESERVE) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "Insufficient space for safe filename-index write",
        ));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use fyler_core::undo::FileIdentity;
    use std::time::{Duration, UNIX_EPOCH};

    fn sample(relative: &str, file: u128, kind: EntryKind) -> Leaf {
        Leaf {
            relative: relative.to_owned(),
            kind,
            id: FileIdentity {
                volume: 0x1020,
                file,
            },
            meta: EntryMeta {
                created: Some(UNIX_EPOCH - Duration::new(2, 3)),
                modified: Some(UNIX_EPOCH + Duration::new(8, 9)),
                hidden: true,
                size: Some(42),
                ..EntryMeta::default()
            },
        }
    }

    #[test]
    fn round_trip_unicode_parts_identity_and_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("generation.pack");
        let leaves = vec![
            sample("雪/α.txt", 17, EntryKind::File),
            sample("雪/猫", 18, EntryKind::Dir),
        ];
        let packed = Packed::write(&path, 23, leaves.clone().into_iter())?;
        assert_eq!(packed.len(), 2);
        assert_eq!(packed.parts(0), ("雪/", "α.txt", EntryKind::File));
        assert_eq!(packed.file_id(0), 17);
        assert_eq!(packed.leaf(0)?, leaves[0]);
        assert_eq!(Packed::open(&path, 23)?.leaf(1)?, leaves[1]);
        assert!(Packed::open(&path, 24).is_err());
        assert!(Packed::write(&path, 23, std::iter::empty()).is_err());
        Ok(())
    }

    #[test]
    fn rejects_corruption_and_invalid_input() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("generation.pack");
        let leaf = sample("a/b", 1, EntryKind::File);
        assert!(Packed::write(&path, 1, vec![leaf.clone(), leaf.clone()].into_iter()).is_err());
        assert!(
            Packed::write(
                &path,
                1,
                vec![sample("../escape", 1, EntryKind::File)].into_iter()
            )
            .is_err()
        );
        assert!(
            Packed::write(
                &dir.path().join("absolute.pack"),
                1,
                vec![sample("/rooted", 2, EntryKind::File)].into_iter()
            )
            .is_err()
        );
        Packed::write(&path, 1, vec![leaf].into_iter())?;
        let mut bytes = std::fs::read(&path)?;
        bytes[HEADER + 16] = 0xff;
        std::fs::write(&path, bytes)?;
        assert!(Packed::open(&path, 1).is_err());
        Ok(())
    }
    #[test]
    fn rejects_root_directory_prefix() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("generation.pack");
        Packed::write(
            &path,
            1,
            vec![sample("a/x", 1, EntryKind::File)].into_iter(),
        )?;
        let mut bytes = std::fs::read(&path)?;
        bytes[HEADER + 4..HEADER + 8].copy_from_slice(&1u32.to_le_bytes());
        let strings_start = HEADER + HOT_RECORD + COLD_RECORD;
        bytes[strings_start] = b'/';
        let mut checksum = crc32fast::Hasher::new();
        checksum.update(&bytes[..36]);
        checksum.update(&bytes[HEADER..]);
        bytes[36..40].copy_from_slice(&checksum.finalize().to_le_bytes());
        std::fs::write(&path, bytes)?;
        assert!(Packed::open(&path, 1).is_err());
        Ok(())
    }

    #[test]
    fn repeated_prefixes_keep_path_validation_and_ordering() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("generation.pack");
        let leaves = vec![
            sample("shared/a", 1, EntryKind::File),
            sample("shared/b", 2, EntryKind::File),
            sample("shared/deeper/c", 3, EntryKind::File),
        ];
        let packed = Packed::write(&path, 1, leaves.into_iter())?;
        assert_eq!(packed.len(), 3);
        assert!(
            Packed::write(
                &dir.path().join("invalid.pack"),
                1,
                vec![sample("shared/a.", 4, EntryKind::File)].into_iter()
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn space_check_requires_encoded_size_and_reserve() {
        let reserve = crate::global_index::FREE_RESERVE;
        assert!(ensure_space(reserve + 41, 41).is_ok());
        assert_eq!(
            ensure_space(reserve + 40, 41).unwrap_err().kind(),
            io::ErrorKind::StorageFull
        );
    }
}
