#![cfg(windows)]

use std::path::PathBuf;

use fyler_fsops::long_path::from_fs;
use tempfile::TempDir;
use trash::TrashItem;

struct RecycleFixture {
    _temp: TempDir,
    parent: PathBuf,
}

impl RecycleFixture {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        // The Shell reports the canonical original parent, not necessarily TEMP's
        // spelling (e.g. a short-name profile on a Windows CI runner).
        let parent = from_fs(&temp.path().canonicalize()?);
        Ok(Self {
            _temp: temp,
            parent,
        })
    }

    fn path(&self) -> PathBuf {
        self.parent.join("same.txt")
    }

    fn find(&self, exclude: Option<&TrashItem>) -> TrashItem {
        let path = self.path();
        trash::os_limited::list()
            .unwrap()
            .into_iter()
            .find(|item| {
                from_fs(&item.original_path()) == path
                    && !exclude.is_some_and(|known| item.id == known.id)
            })
            .expect("fixture item should be in the Recycle Bin")
    }
}

impl Drop for RecycleFixture {
    fn drop(&mut self) {
        if let Ok(items) = trash::os_limited::list() {
            let fixture_path = self.path();
            let _ = trash::os_limited::purge_all(
                items
                    .iter()
                    .filter(|item| from_fs(&item.original_path()) == fixture_path),
            );
        }
    }
}

#[test]
fn exact_recycle_restore_preserves_duplicate_and_occupied_destination() {
    let fixture = RecycleFixture::new().unwrap();
    let path = fixture.path();

    std::fs::write(&path, b"first").unwrap();
    trash::delete(&path).unwrap();
    let first = fixture.find(None);

    std::fs::write(&path, b"second").unwrap();
    trash::delete(&path).unwrap();
    let second = fixture.find(Some(&first));
    assert_ne!(first.id, second.id);

    trash::os_limited::restore_all([first.clone()]).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    assert!(
        trash::os_limited::list()
            .unwrap()
            .iter()
            .any(|item| item.id == second.id)
    );

    // restore_all's current-path existence precheck must fail closed, without Shell UI.
    assert!(path.exists());
    assert!(matches!(
        trash::os_limited::restore_all([second.clone()]),
        Err(trash::Error::RestoreCollision { .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), b"first");
    assert!(
        trash::os_limited::list()
            .unwrap()
            .iter()
            .any(|item| item.id == second.id)
    );
}

/// Uses only files generated under this fixture's unique temporary root.
/// Invoke on a clean disposable Windows profile, never on the host desktop.
#[test]
fn read_only_preview_rebinds_exact_same_name_entries_without_restoring() -> anyhow::Result<()> {
    use fyler_fsops::recycle::{list_recycle_bin, purge::preview_approved};
    use std::os::windows::ffi::OsStrExt;
    let fixture = RecycleFixture::new()?;
    let path = fixture.path();
    std::fs::write(&path, b"first")?;
    trash::delete(&path)?;
    let first = fixture.find(None);
    std::fs::write(&path, b"second")?;
    trash::delete(&path)?;
    let second = fixture.find(Some(&first));
    let entries = list_recycle_bin(None)?;
    let target = |entry: &TrashItem| {
        entries
            .iter()
            .find(|row| {
                from_fs(&row.original_parent) == fixture.parent
                    && row.name == "same.txt"
                    && entry.id.encode_wide().eq(row.shell_id().iter().copied())
            })
            .and_then(|row| row.target.as_ref())
            .expect("exact generated target")
    };
    assert_eq!(preview_approved(target(&first), 0, 0)?.data, b"first");
    assert_eq!(preview_approved(target(&second), 0, 0)?.data, b"second");
    assert!(!path.exists());
    assert_eq!(fixture.find(Some(&first)).id, second.id);
    trash::os_limited::restore_all([first.clone()])?;
    assert!(preview_approved(target(&first), 0, 0).is_err());
    assert_eq!(preview_approved(target(&second), 0, 0)?.data, b"second");
    assert_eq!(std::fs::read(&path)?, b"first");
    Ok(())
}
