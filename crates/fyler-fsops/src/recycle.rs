//! Recycle Bin deletion, restoration, and read-only enumeration.

use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use serde::{Deserialize, Serialize};
use trash::TrashItem;

#[cfg(windows)]
pub mod purge;
pub mod restore_evidence;
#[cfg(windows)]
pub mod watch;

/// One physical item in the Windows Recycle Bin.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RecycleEntry {
    pub name: String,
    pub original_parent: PathBuf,
    pub deleted_at: Option<String>,
    pub size_bytes: Option<u64>,
    pub kind: Option<String>,
    #[serde(default)]
    pub is_folder: Option<bool>,
    pub(crate) identity: Vec<u16>,
    /// Identity is captured in the bounded Shell process, never by the UI.
    /// A row that cannot be bound remains readable but cannot be changed.
    #[cfg(windows)]
    #[serde(default)]
    pub target: Option<purge::PurgeTarget>,
}

impl RecycleEntry {
    pub fn shell_id(&self) -> &[u16] {
        &self.identity
    }
}

/// Read the Recycle Bin without enumerating the contents of deleted folders.
#[cfg(windows)]
pub fn list_recycle_bin(drive: Option<char>) -> anyhow::Result<Vec<RecycleEntry>> {
    let _apartment = crate::openwith::ComApartment::initialize()?;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::{PROPERTYKEY, SYSTEMTIME};
    use windows::Win32::Storage::EnhancedStorage::{PKEY_FileName, PKEY_ItemTypeText, PKEY_Size};
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToBSTR};
    use windows::Win32::System::SystemServices::SFGAO_FOLDER;
    use windows::Win32::System::Time::FileTimeToSystemTime;
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, FOLDERID_RecycleBinFolder, IEnumShellItems, IShellItem, IShellItem2,
        KF_FLAG_DEFAULT, PID_DISPLACED_DATE, PID_DISPLACED_FROM, PSGUID_DISPLACED,
        SHGetKnownFolderItem, SIGDN_DESKTOPABSOLUTEPARSING,
    };
    use windows::core::Interface;

    const LOCATION: PROPERTYKEY = PROPERTYKEY {
        fmtid: PSGUID_DISPLACED,
        pid: PID_DISPLACED_FROM,
    };
    const DATE: PROPERTYKEY = PROPERTYKEY {
        fmtid: PSGUID_DISPLACED,
        pid: PID_DISPLACED_DATE,
    };
    let mut entries = Vec::new();
    unsafe {
        let bin: IShellItem =
            SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)?;
        let enumerator: IEnumShellItems = bin.BindToHandler(None, &BHID_EnumItems)?;
        loop {
            let mut fetched = 0;
            let mut slot = [None];
            enumerator.Next(&mut slot, Some(&mut fetched))?;
            if fetched == 0 {
                break;
            }
            let Some(item) = slot[0].as_ref() else {
                anyhow::bail!("Recycle Bin enumeration returned an empty item");
            };
            let shell: IShellItem2 = item.cast()?;
            let mut property = shell.GetProperty(&LOCATION)?;
            let location = PropVariantToBSTR(&property);
            PropVariantClear(&mut property)?;
            let parent = PathBuf::from(OsString::from_wide(&location?));
            if drive.is_some_and(|drive| !matches_drive(&parent, drive)) {
                continue;
            }

            let wide = item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING)?;
            let mut n = 0;
            while *wide.0.add(n) != 0 {
                n += 1;
            }
            let identity = std::slice::from_raw_parts(wide.0, n).to_vec();
            windows::Win32::System::Com::CoTaskMemFree(Some(wide.0.cast()));
            let name_ptr = shell.GetString(&PKEY_FileName)?;
            let mut name_len = 0;
            while *name_ptr.0.add(name_len) != 0 {
                name_len += 1;
            }
            let name = String::from_utf16_lossy(std::slice::from_raw_parts(name_ptr.0, name_len));
            windows::Win32::System::Com::CoTaskMemFree(Some(name_ptr.0.cast()));
            let time = shell.GetFileTime(&DATE).ok();
            let (deleted_at, ticks) = time
                .map(|time| {
                    let ticks = ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64;
                    let mut utc = SYSTEMTIME::default();
                    let display = FileTimeToSystemTime(&time, &mut utc).ok().map(|_| {
                        format!(
                            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                            utc.wYear, utc.wMonth, utc.wDay, utc.wHour, utc.wMinute, utc.wSecond
                        )
                    });
                    (display, ticks)
                })
                .unwrap_or((None, 0));
            let mut entry = RecycleEntry {
                name,
                original_parent: parent,
                deleted_at,
                size_bytes: shell.GetUInt64(&PKEY_Size).ok(),
                kind: shell.GetString(&PKEY_ItemTypeText).ok().map(|value| {
                    let mut len = 0;
                    while *value.0.add(len) != 0 {
                        len += 1;
                    }
                    let result = String::from_utf16_lossy(std::slice::from_raw_parts(value.0, len));
                    windows::Win32::System::Com::CoTaskMemFree(Some(value.0.cast()));
                    result
                }),
                is_folder: item
                    .GetAttributes(SFGAO_FOLDER)
                    .ok()
                    .map(|flags| flags.contains(SFGAO_FOLDER)),
                identity,
                target: None,
            };
            entry.target = purge::PurgeTarget::capture(item, &entry).ok();
            entries.push((ticks, entry));
        }
    }
    entries.sort_by_key(|(ticks, _)| std::cmp::Reverse(*ticks));
    Ok(entries.into_iter().map(|(_, entry)| entry).collect())
}

#[cfg(windows)]
fn drive_letter(parent: &Path) -> Option<char> {
    use std::path::{Component, Prefix};

    let Some(Component::Prefix(prefix)) = parent.components().next() else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(letter as char),
        _ => None,
    }
}

#[cfg(windows)]
fn matches_drive(parent: &Path, drive: char) -> bool {
    drive_letter(parent).is_some_and(|actual| actual.eq_ignore_ascii_case(&drive))
}

#[cfg(not(windows))]
pub fn list_recycle_bin(_: Option<char>) -> anyhow::Result<Vec<RecycleEntry>> {
    anyhow::bail!("Recycle Bin listing is available only on Windows")
}

/// ファイル/ディレクトリをごみ箱へ移動する。
///
/// 実装契約:
/// - 初期実装は `trash` クレートでよい
/// - IFileOperation COM APIへ置き換える場合は**専用のCOM STAスレッド**が必要
///   (tokioのワーカースレッドに直接投げられない。DESIGN.md「その他の対応事項」)。
///   置き換え時はこの関数のシグネチャは変えず内部実装だけ差し替えること
/// - `trash`クレートによる拡張形式パスの受け入れは未検証。MAX_PATH超の
///   ごみ箱削除はWindows実機で要検証(M7残件)
pub fn delete_to_recycle_bin(path: &Path) -> anyhow::Result<()> {
    trash::delete(path)
        .with_context(|| format!("Failed to move to recycle bin: {}", path.display()))
}

/// ごみ箱から `original_path` に一致するitemを復元する(複数あれば最新の削除時刻を選ぶ)。
///
/// 復元は既存エントリの移動(Windows: `IFileOperation::MoveItem`)であり、
/// symlink/junctionでもリンク作成用の特権を一切要しない。itemが見つからない
/// (ごみ箱が空にされた等)場合や、復元先が既に占有されている場合は明確なErrを返す。
pub fn restore_from_recycle_bin(original_path: &Path) -> anyhow::Result<()> {
    let items = trash::os_limited::list().context("Failed to list the recycle bin")?;
    let item = select_restore_candidate(&items, original_path)
        .ok_or_else(|| {
            anyhow!(
                "\"{}\" was not found in the recycle bin (it may have been emptied)",
                original_path.display()
            )
        })?
        .clone();
    trash::os_limited::restore_all([item]).map_err(|error| match error {
        trash::Error::RestoreCollision { path, .. } => anyhow!(
            "Failed to restore \"{}\" from the recycle bin: the restore destination is already occupied ({})",
            original_path.display(),
            path.display()
        ),
        other => anyhow::Error::new(other).context(format!(
            "Failed to restore \"{}\" from the recycle bin",
            original_path.display()
        )),
    })
}

/// `original_path` に一致するitemがごみ箱に存在するかを確認する(preflight用)。
///
/// `list()` 自体が失敗した場合はErrを返す。検証を助言に留めたい呼び出し側
/// (undoのvalidate)がErrを「未確認」として扱い、実行時
/// ([`restore_from_recycle_bin`])のfail fastに委ねる。
pub(crate) fn has_restore_candidate(original_path: &Path) -> anyhow::Result<bool> {
    let items = trash::os_limited::list().context("Failed to list the recycle bin")?;
    Ok(select_restore_candidate(&items, original_path).is_some())
}

/// `items` のうち `original_path` に一致する最新のものを選ぶ純関数。
///
/// 削除時に拡張形式(`\\?\`)パスで `trash::delete` された可能性があるため、
/// 両辺を [`crate::long_path::from_fs`] で表示形式へ正規化してから比較する。
/// 複数マッチした場合は `time_deleted` が最大のものを返す。
fn select_restore_candidate<'a>(
    items: &'a [TrashItem],
    original_path: &Path,
) -> Option<&'a TrashItem> {
    let target = crate::long_path::from_fs(original_path);
    items
        .iter()
        .filter(|item| crate::long_path::from_fs(&item.original_path()) == target)
        .max_by_key(|item| item.time_deleted)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::*;

    fn item(parent: &str, name: &str, time_deleted: i64) -> TrashItem {
        TrashItem {
            id: OsString::from(format!("{parent}/{name}#{time_deleted}")),
            name: OsString::from(name),
            original_parent: PathBuf::from(parent),
            time_deleted,
        }
    }

    #[test]
    fn select_restore_candidate_returns_none_without_a_match() {
        let items = vec![item("/tmp/a", "foo", 1)];
        assert!(select_restore_candidate(&items, Path::new("/tmp/b/foo")).is_none());
    }

    #[test]
    fn select_restore_candidate_returns_the_sole_match() {
        let items = vec![item("/tmp/a", "foo", 1), item("/tmp/a", "bar", 2)];
        let found = select_restore_candidate(&items, Path::new("/tmp/a/foo")).unwrap();
        assert_eq!(found.name, OsString::from("foo"));
        assert_eq!(found.time_deleted, 1);
    }

    #[test]
    fn select_restore_candidate_picks_the_latest_time_deleted() {
        let items = vec![
            item("/tmp/a", "foo", 1),
            item("/tmp/a", "foo", 5),
            item("/tmp/a", "foo", 3),
        ];
        let found = select_restore_candidate(&items, Path::new("/tmp/a/foo")).unwrap();
        assert_eq!(found.time_deleted, 5);
    }
    #[cfg(windows)]
    #[test]
    fn drive_filter_supports_normal_and_verbatim_drive_paths() {
        for path in [Path::new(r"D:\fixture"), Path::new(r"\\?\D:\fixture")] {
            assert_eq!(drive_letter(path), Some('D'));
            assert!(matches_drive(path, 'd'));
            assert!(!matches_drive(path, 'C'));
        }
        for path in [Path::new(r"\\server\share\fixture"), Path::new("relative")] {
            assert_eq!(drive_letter(path), None);
            assert!(!matches_drive(path, 'D'));
        }
    }

    #[cfg(windows)]
    struct RecycleFixture {
        _temp: tempfile::TempDir,
        canonical_parent: PathBuf,
        name: &'static str,
    }

    #[cfg(windows)]
    impl RecycleFixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            // trash canonicalizes the parent before submitting deletion to the
            // Shell, then converts the verbatim path to a normal parsing name.
            // The temporary directory's original path can contain a short
            // (8.3) component or refer to the drive through an alias.
            let canonical_parent = crate::long_path::from_fs(&temp.path().canonicalize().unwrap());
            Self {
                _temp: temp,
                canonical_parent,
                name: "recycle-fixture.txt",
            }
        }

        fn matches_parent(&self, parent: &Path) -> bool {
            crate::long_path::from_fs(parent) == self.canonical_parent
        }

        fn matches(&self, parent: &Path, name: &std::ffi::OsStr) -> bool {
            name == self.name && self.matches_parent(parent)
        }
    }

    #[cfg(windows)]
    impl Drop for RecycleFixture {
        fn drop(&mut self) {
            if let Ok(items) = trash::os_limited::list() {
                let matching = items
                    .into_iter()
                    .filter(|item| self.matches(&item.original_parent, &item.name));
                let _ = trash::os_limited::purge_all(matching);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn fixture_matches_only_its_own_parent_and_filename_in_both_path_forms() {
        let fixture = RecycleFixture::new();
        let normal = &fixture.canonical_parent;
        let extended = crate::long_path::to_extended(normal).unwrap();
        let name = std::ffi::OsStr::new(fixture.name);
        assert!(fixture.matches(normal, name));
        assert!(fixture.matches(&extended, name));
        assert!(!fixture.matches(&normal.join("other"), name));
        assert!(!fixture.matches(normal, std::ffi::OsStr::new("other.txt")));
    }

    #[cfg(windows)]
    #[test]
    fn list_recycle_bin_reports_two_deleted_items_from_the_fixture_parent() {
        let fixture = RecycleFixture::new();
        let path = fixture.canonical_parent.join(fixture.name);
        std::fs::write(&path, b"first").unwrap();
        delete_to_recycle_bin(&path).unwrap();
        assert!(!path.exists());
        std::fs::write(&path, b"second").unwrap();
        delete_to_recycle_bin(&path).unwrap();
        assert!(!path.exists());

        let drive = drive_letter(&fixture.canonical_parent)
            .expect("Recycle Bin fixture must be on a local drive");
        let entries = list_recycle_bin(Some(drive)).unwrap();
        let found: Vec<_> = entries
            .iter()
            .filter(|entry| fixture.matches(&entry.original_parent, entry.name.as_ref()))
            .collect();
        let all_entries = list_recycle_bin(None).unwrap();
        if found.len() != 2 {
            // Print counts rather than any unrelated Recycle Bin entries. An
            // unfiltered match points at drive filtering; one-sided matches
            // point at a name/path mismatch rather than a missing Shell item.
            let counts = |entries: &[RecycleEntry]| {
                (
                    entries.len(),
                    entries.iter().filter(|e| e.name == fixture.name).count(),
                    entries
                        .iter()
                        .filter(|e| fixture.matches_parent(&e.original_parent))
                        .count(),
                    entries
                        .iter()
                        .filter(|e| fixture.matches(&e.original_parent, e.name.as_ref()))
                        .count(),
                )
            };
            let trash_counts = trash::os_limited::list().ok().map(|items| {
                (
                    items.len(),
                    items.iter().filter(|e| e.name == fixture.name).count(),
                    items
                        .iter()
                        .filter(|e| fixture.matches_parent(&e.original_parent))
                        .count(),
                    items
                        .iter()
                        .filter(|e| fixture.matches(&e.original_parent, &e.name))
                        .count(),
                )
            });
            panic!(
                "Expected two items under {:?} on drive {drive}; \
                 counts (total, name, parent, both): filtered={:?}, all={:?}, trash={trash_counts:?}",
                fixture.canonical_parent,
                counts(&entries),
                counts(&all_entries)
            );
        }
        assert_ne!(found[0].identity, found[1].identity);
        assert!(!found[0].identity.is_empty() && !found[1].identity.is_empty());
        let mut sizes: Vec<_> = found
            .iter()
            .map(|entry| entry.size_bytes.unwrap())
            .collect();
        sizes.sort_unstable();
        assert_eq!(sizes, [5, 6]);
        assert!(
            found
                .iter()
                .all(|entry| entry.deleted_at.is_some() && entry.kind.is_some())
        );

        assert!(found.iter().all(|found| {
            all_entries
                .iter()
                .any(|entry| entry.identity == found.identity)
        }));
        let other_drive = if drive.eq_ignore_ascii_case(&'C') {
            'Z'
        } else {
            'C'
        };
        let other_entries = list_recycle_bin(Some(other_drive)).unwrap();
        assert!(
            other_entries
                .iter()
                .all(|entry| { !fixture.matches(&entry.original_parent, entry.name.as_ref()) })
        );
    }
}
