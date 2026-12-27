#![cfg(windows)]

use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use fyler_core::undo::FileIdentity;
use fyler_fsops::identity::capture_identity;
use fyler_fsops::long_path::from_fs;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH};
use windows::core::PCWSTR;

struct ComApartment;

impl ComApartment {
    fn initialize() -> anyhow::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    parent: PathBuf,
    name: &'static str,
}

impl Fixture {
    fn new(name: &'static str) -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        // trash canonicalizes paths before passing them to the Shell. A runner
        // may have a short-name TEMP path; keep the actual parent in display form.
        let parent = from_fs(&temp.path().canonicalize()?);
        Ok(Self {
            _temp: temp,
            parent,
            name,
        })
    }

    fn path(&self) -> PathBuf {
        self.parent.join(self.name)
    }

    fn matches(&self, parent: &Path, name: &std::ffi::OsStr) -> bool {
        from_fs(parent) == self.parent && name == self.name
    }

    fn recycle(&self, contents: &[u8]) -> anyhow::Result<FileIdentity> {
        fs::write(self.path(), contents)?;
        let identity = capture_identity(&self.path())?;
        trash::delete(self.path())?;
        Ok(identity)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(items) = trash::os_limited::list() {
            let fixture_items = items
                .into_iter()
                .filter(|item| self.matches(&item.original_parent, &item.name));
            let _ = trash::os_limited::purge_all(fixture_items);
        }
    }
}

fn fixture_items(fixture: &Fixture) -> anyhow::Result<Vec<trash::TrashItem>> {
    Ok(trash::os_limited::list()?
        .into_iter()
        .filter(|item| fixture.matches(&item.original_parent, &item.name))
        .collect())
}

#[test]
fn approved_recycle_snapshot_preserves_later_duplicate() -> anyhow::Result<()> {
    let _com = ComApartment::initialize()?;
    let fixture = Fixture::new("fyler-recycle-purge-fixture.bin")?;

    fixture.recycle(b"first")?;
    let first = fixture_items(&fixture)?.pop().expect("first fixture item");
    let first_entry = fyler_fsops::recycle::list_recycle_bin(None)?
        .into_iter()
        .find(|entry| fixture.matches(&entry.original_parent, entry.name.as_ref()))
        .expect("first fixture entry");
    let mut approved = fyler_fsops::recycle::purge::PurgeTarget::prepare(&[first_entry])?;
    let first_target = approved.pop().expect("first purge target");

    let second_identity = fixture.recycle(b"second")?;
    let before_addition = fixture_items(&fixture)?;
    assert_eq!(before_addition.len(), 2);
    let second = before_addition
        .iter()
        .find(|item| item.id != first.id)
        .expect("second fixture item");
    let second_entry = fyler_fsops::recycle::list_recycle_bin(None)?
        .into_iter()
        .find(|entry| {
            fixture.matches(&entry.original_parent, entry.name.as_ref())
                && entry.size_bytes == Some(6)
        })
        .expect("second fixture entry");
    let mut approved = fyler_fsops::recycle::purge::PurgeTarget::prepare(&[second_entry])?;
    let second_target = approved.pop().expect("second purge target");
    let approved_ids = [first.id.clone(), second.id.clone()];

    // Remove an approved item externally and verify the approved snapshot is now missing.
    trash::os_limited::purge_all([first])?;
    assert_eq!(
        fyler_fsops::recycle::purge::purge_approved(&first_target),
        fyler_fsops::recycle::purge::PurgeOutcome::Missing
    );
    let after_external_delete = fixture_items(&fixture)?;
    assert_eq!(after_external_delete.len(), 1);
    assert!(
        after_external_delete
            .iter()
            .any(|item| item.id == approved_ids[1])
    );

    // Probe SIGDN_FILESYSPATH only after rebinding the currently enumerated item.
    // Emit capability and identity booleans, never the physical path.
    let approved = after_external_delete
        .iter()
        .find(|item| item.id == approved_ids[1])
        .expect("approved fixture item remains enumerated");
    let id_wide: Vec<u16> = approved.id.encode_wide().chain(Some(0)).collect();
    let shell_item: IShellItem =
        unsafe { SHCreateItemFromParsingName(PCWSTR(id_wide.as_ptr()), None)? };
    let physical = unsafe { shell_item.GetDisplayName(SIGDN_FILESYSPATH) };
    let (physical_available, identity_matches) = match physical {
        Ok(name) => {
            let mut len = 0;
            unsafe {
                while *name.0.add(len) != 0 {
                    len += 1;
                }
            }
            let path = PathBuf::from(std::ffi::OsString::from_wide(unsafe {
                std::slice::from_raw_parts(name.0, len)
            }));
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(name.0.cast())) };
            if path.exists() {
                (true, capture_identity(&path).ok() == Some(second_identity))
            } else {
                (true, false)
            }
        }
        Err(_) => (false, false),
    };
    eprintln!(
        "SIGDN_FILESYSPATH available={physical_available} fyler_identity_matches={identity_matches}"
    );

    // Add a same-original-path item after freezing both approved targets.
    fixture.recycle(b"later duplicate")?;
    let current = fixture_items(&fixture)?;
    assert_eq!(current.len(), 2);
    assert!(current.iter().any(|item| item.id == approved_ids[1]));

    assert_eq!(
        fyler_fsops::recycle::purge::purge_approved(&second_target),
        fyler_fsops::recycle::purge::PurgeOutcome::Purged
    );

    let after_purge = fixture_items(&fixture)?;
    assert_eq!(after_purge.len(), 1);
    assert!(!after_purge.iter().any(|item| item.id == approved_ids[1]));
    Ok(())
}
#[test]
fn approved_purge_removes_nonempty_directory_shell_row() -> anyhow::Result<()> {
    let _com = ComApartment::initialize()?;
    let fixture = Fixture::new("fyler-recycle-purge-nonempty-directory-fixture")?;
    let path = fixture.path();
    fs::create_dir_all(path.join("nested"))?;
    fs::write(path.join("nested").join("fixture.txt"), b"fixture")?;
    trash::delete(&path)?;
    let entry = fyler_fsops::recycle::list_recycle_bin(None)?
        .into_iter()
        .find(|entry| fixture.matches(&entry.original_parent, entry.name.as_ref()))
        .expect("recycled directory Shell row");
    let mut approved = fyler_fsops::recycle::purge::PurgeTarget::prepare(&[entry])?;
    let target = approved.pop().expect("approved directory purge target");

    assert_eq!(
        fyler_fsops::recycle::purge::purge_approved(&target),
        fyler_fsops::recycle::purge::PurgeOutcome::Purged
    );
    assert!(
        !fyler_fsops::recycle::list_recycle_bin(None)?
            .iter()
            .any(|entry| { fixture.matches(&entry.original_parent, entry.name.as_ref()) })
    );
    Ok(())
}

#[test]
fn restoring_a_captured_row_skips_collision_and_never_picks_the_newest_name() -> anyhow::Result<()>
{
    use fyler_fsops::recycle::purge::{RestoreOutcome, restore_approved};
    let _com = ComApartment::initialize()?;
    let fixture = Fixture::new("fyler-選択-restore.txt")?;
    let first = fixture.recycle(b"approved")?;
    let entry = fyler_fsops::recycle::list_recycle_bin(None)?
        .into_iter()
        .find(|row| fixture.matches(&row.original_parent, row.name.as_ref()))
        .expect("unique generated item");
    let target = entry
        .target
        .as_ref()
        .expect("identity captured by the listing");
    fixture.recycle(b"newer")?;
    let newer_id = fixture_items(&fixture)?
        .into_iter()
        .find(|row| !row.id.encode_wide().eq(entry.shell_id().iter().copied()))
        .expect("newer duplicate remains separately identifiable")
        .id;
    fs::write(fixture.path(), b"occupied")?;
    let occupied = capture_identity(&fixture.path())?;
    let skipped = restore_approved(target);
    assert!(
        matches!(&skipped, RestoreOutcome::Skipped(reason)
            if reason.starts_with("Original location already has an item; nothing was overwritten.")),
        "expected the occupied-destination skip, got {skipped:?}"
    );
    assert_eq!(fs::read(fixture.path())?, b"occupied");
    assert_eq!(capture_identity(&fixture.path())?, occupied);
    let remaining = fixture_items(&fixture)?;
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().any(|row| row.id == newer_id));
    assert!(
        remaining
            .iter()
            .any(|row| row.id.encode_wide().eq(entry.shell_id().iter().copied()))
    );
    // Resolve the collision separately and approve the same exact row afresh.
    let unchanged = fixture.parent.join("unchanged.txt");
    fs::rename(fixture.path(), &unchanged)?;
    let refreshed = fyler_fsops::recycle::list_recycle_bin(None)?
        .into_iter()
        .find(|row| {
            row.shell_id() == entry.shell_id()
                && fixture.matches(&row.original_parent, row.name.as_ref())
        })
        .expect("original approved row remains available for fresh review");
    let mut approved = fyler_fsops::recycle::purge::PurgeTarget::prepare(&[refreshed])?;
    let target = approved.pop().expect("fresh exact restore target");
    match restore_approved(&target) {
        RestoreOutcome::Restored => (),
        RestoreOutcome::RestoredWithEvidence(evidence) => {
            assert!(target.attests_restore(&evidence));
        }
        other => panic!("expected successful exact restore, got {other:?}"),
    }
    assert_eq!(capture_identity(&fixture.path())?, first);
    assert_eq!(fs::read(fixture.path())?, b"approved");
    assert_eq!(capture_identity(&unchanged)?, occupied);
    assert_eq!(fs::read(&unchanged)?, b"occupied");
    let remaining = fixture_items(&fixture)?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, newer_id);
    assert_eq!(restore_approved(&target), RestoreOutcome::Missing);
    Ok(())
}
