#![cfg(windows)]

use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use fyler_core::undo::FileIdentity;
use fyler_fsops::identity::capture_identity;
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
    parent: tempfile::TempDir,
    name: &'static str,
}

impl Fixture {
    fn path(&self) -> PathBuf {
        self.parent.path().join(self.name)
    }

    fn recycle(&self) -> anyhow::Result<FileIdentity> {
        fs::write(self.path(), b"fixture")?;
        let identity = capture_identity(&self.path())?;
        trash::delete(self.path())?;
        Ok(identity)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(items) = trash::os_limited::list() {
            let fixture_items = items.into_iter().filter(|item| {
                item.original_parent == self.parent.path() && item.name == self.name
            });
            let _ = trash::os_limited::purge_all(fixture_items);
        }
    }
}

fn fixture_items(parent: &Path, name: &str) -> anyhow::Result<Vec<trash::TrashItem>> {
    Ok(trash::os_limited::list()?
        .into_iter()
        .filter(|item| item.original_parent == parent && item.name == name)
        .collect())
}

#[test]
fn approved_recycle_snapshot_preserves_later_duplicate() -> anyhow::Result<()> {
    let _com = ComApartment::initialize()?;
    let fixture = Fixture {
        parent: tempfile::tempdir()?,
        name: "fyler-recycle-purge-fixture.bin",
    };

    fixture.recycle()?;
    let first = fixture_items(fixture.parent.path(), fixture.name)?
        .pop()
        .expect("first fixture item");
    let second_identity = fixture.recycle()?;
    let before_addition = fixture_items(fixture.parent.path(), fixture.name)?;
    assert_eq!(before_addition.len(), 2);
    let second = before_addition
        .iter()
        .find(|item| item.id != first.id)
        .expect("second fixture item");
    let approved_ids = [first.id.clone(), second.id.clone()];

    // Remove an approved item externally and prove exact-ID enumeration sees it gone.
    trash::os_limited::purge_all([first])?;
    let after_external_delete = fixture_items(fixture.parent.path(), fixture.name)?;
    assert!(
        !after_external_delete
            .iter()
            .any(|item| item.id == approved_ids[0])
    );
    assert!(
        after_external_delete
            .iter()
            .any(|item| item.id == approved_ids[1])
    );

    // Probe SIGDN_FILESYSPATH only after rebinding a currently enumerated approved ID.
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

    // Add a same-original-path item after freezing the allowlist.
    fixture.recycle()?;
    let current = fixture_items(fixture.parent.path(), fixture.name)?;
    assert_eq!(current.len(), 2);
    assert!(current.iter().any(|item| item.id == approved_ids[1]));
    let selected: Vec<_> = current
        .into_iter()
        .filter(|item| approved_ids.iter().any(|id| id == &item.id))
        .collect();
    assert_eq!(selected.len(), 1);
    trash::os_limited::purge_all(&selected)?;

    let after_purge = fixture_items(fixture.parent.path(), fixture.name)?;
    assert_eq!(after_purge.len(), 1);
    assert!(
        !after_purge
            .iter()
            .any(|item| approved_ids.iter().any(|id| id == &item.id))
    );
    Ok(())
}
