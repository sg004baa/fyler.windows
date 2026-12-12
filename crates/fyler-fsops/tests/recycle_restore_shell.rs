#![cfg(windows)]

use std::path::{Path, PathBuf};

use tempfile::TempDir;
use trash::TrashItem;

struct RecycleFixture {
    temp: TempDir,
}

impl RecycleFixture {
    fn find(&self, path: &Path, exclude: Option<&TrashItem>) -> TrashItem {
        trash::os_limited::list()
            .unwrap()
            .into_iter()
            .find(|item| {
                item.original_path() == path && !exclude.is_some_and(|known| item.id == known.id)
            })
            .expect("fixture item should be in the Recycle Bin")
    }
}

impl Drop for RecycleFixture {
    fn drop(&mut self) {
        if let Ok(items) = trash::os_limited::list() {
            let fixture_path = self.temp.path().join("same.txt");
            let _ = trash::os_limited::purge_all(
                items
                    .iter()
                    .filter(|item| item.original_path() == fixture_path),
            );
        }
    }
}

#[test]
fn exact_recycle_restore_preserves_duplicate_and_occupied_destination() {
    let temp = tempfile::tempdir().unwrap();
    let path: PathBuf = temp.path().join("same.txt");
    let fixture = RecycleFixture { temp };

    std::fs::write(&path, b"first").unwrap();
    trash::delete(&path).unwrap();
    let first = fixture.find(&path, None);

    std::fs::write(&path, b"second").unwrap();
    trash::delete(&path).unwrap();
    let second = fixture.find(&path, Some(&first));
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
