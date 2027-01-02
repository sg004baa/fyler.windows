use std::collections::HashMap;
use std::fs;
use std::path::Path;

use fyler_core::tree::EntryKind;
use tempfile::TempDir;

use super::*;

fn ntfs_root(temp: &TempDir) -> IndexRoot {
    let path = temp.path().to_path_buf();
    IndexRoot {
        identity: crate::catalog::current_root_identity(&path).unwrap(),
        volume: Some(
            crate::drives::VolumeLocation::capture(&path)
                .unwrap()
                .volume_device(),
        ),
        path,
    }
}

fn create_file(path: &Path, contents: &[u8]) {
    fs::write(path, contents).unwrap();
}

#[test]
fn bulk_walk_indexes_multiple_pages_and_matches_current_entries() {
    let temp = tempfile::tempdir().unwrap();
    let root = ntfs_root(&temp);
    assert!(crate::directory_page::fixed_ntfs(&root.path).unwrap());

    let nested = root.path.join("nested");
    let excluded = root.path.join("excluded");
    fs::create_dir(&nested).unwrap();
    fs::create_dir(&excluded).unwrap();

    for index in 0..640 {
        create_file(
            &root.path.join(format!("ordinary-{index:04}.dat")),
            b"indexed",
        );
    }
    create_file(
        &root.path.join(format!("{}.txt", "L".repeat(240))),
        b"long name",
    );
    create_file(&root.path.join("résumé-東京.txt"), b"unicode");
    create_file(&root.path.join(".hidden-entry"), b"hidden");
    create_file(&nested.join("child.txt"), b"nested");
    create_file(&excluded.join("not-indexed.txt"), b"excluded");
    fs::hard_link(
        root.path.join("ordinary-0000.dat"),
        root.path.join("alias.dat"),
    )
    .unwrap();

    let excluded_paths = Exclusions::new(vec![excluded], false);
    let mut entries = HashMap::new();
    let summary = bulk::walk(
        &root,
        &excluded_paths,
        || true,
        |entry| {
            entries.insert(entry.relative.clone(), entry);
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(summary.observed as usize, entries.len());
    assert_eq!(summary.inaccessible, 0);
    assert_eq!(entries.len(), 646);
    assert!(!entries.contains_key("excluded"));
    assert!(!entries.contains_key("excluded/not-indexed.txt"));
    assert!(entries.contains_key("nested/child.txt"));
    assert!(entries.contains_key(&format!("{}.txt", "L".repeat(240))));
    assert!(entries.contains_key("résumé-東京.txt"));
    assert!(entries.contains_key(".hidden-entry"));

    let first_id = entries["ordinary-0000.dat"].identity.clone();
    assert_eq!(entries["alias.dat"].identity, first_id);
    for relative in [
        "ordinary-0000.dat",
        "ordinary-0639.dat",
        "alias.dat",
        ".hidden-entry",
        "résumé-東京.txt",
        "nested",
        "nested/child.txt",
    ] {
        let entry = &entries[relative];
        let expected = current_entry(&root, relative, entry.kind)
            .unwrap_or_else(|| panic!("current entry disappeared: {relative}"));
        assert_eq!(entry.identity, expected.0, "identity for {relative}");
        assert_eq!(
            entry.meta.created, expected.1.created,
            "created for {relative}"
        );
        assert_eq!(
            entry.meta.hidden, expected.1.hidden,
            "hidden for {relative}"
        );
        assert_eq!(
            entry.meta.readonly, expected.1.readonly,
            "readonly for {relative}"
        );
        assert_eq!(
            entry.meta.system, expected.1.system,
            "system for {relative}"
        );
        assert_eq!(entry.meta.size, expected.1.size, "size for {relative}");
        assert_eq!(
            entry.meta.modified, expected.1.modified,
            "modified for {relative}"
        );
        assert_eq!(
            entry.meta.is_placeholder, expected.1.is_placeholder,
            "placeholder for {relative}"
        );
    }
}

#[test]
fn bulk_walk_preserves_file_masks_and_scoped_page_semantics() {
    let temp = tempfile::tempdir().unwrap();
    let root = ntfs_root(&temp);
    assert!(crate::directory_page::fixed_ntfs(&root.path).unwrap());
    let scope = root.path.join("scope");
    fs::create_dir(&scope).unwrap();
    create_file(&scope.join("visible.txt"), b"visible");
    create_file(&scope.join("masked.txt"), b"masked");
    create_file(&root.path.join("outside.txt"), b"outside");

    let excluded = Exclusions::new(vec![scope.join("masked.txt")], false);
    let mut entries = Vec::new();
    let summary = walk_scoped(
        &root,
        &scope,
        true,
        &excluded,
        || true,
        |entry| {
            entries.push(entry.relative);
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(summary.observed, 2);
    assert!(entries.contains(&"scope".to_owned()));
    assert!(entries.contains(&"scope/visible.txt".to_owned()));
    assert!(!entries.contains(&"scope/masked.txt".to_owned()));
    assert!(!entries.contains(&"outside.txt".to_owned()));
}

#[test]
fn bulk_walk_rejects_directory_replaced_between_pages() {
    let temp = tempfile::tempdir().unwrap();
    let root = ntfs_root(&temp);
    assert!(crate::directory_page::fixed_ntfs(&root.path).unwrap());

    let nested = root.path.join("nested");
    let moved = root.path.join("moved");
    fs::create_dir(&nested).unwrap();
    for index in 0..1_000 {
        create_file(
            &nested.join(format!("{index:04}-{}.dat", "x".repeat(96))),
            b"entry",
        );
    }

    let mut replaced = false;
    let mut children_emitted_after_replacement = 0;
    let result = bulk::walk(
        &root,
        &Exclusions::default(),
        || true,
        |entry| {
            if entry.relative.starts_with("nested/") && !replaced {
                fs::rename(&nested, &moved).unwrap();
                assert!(moved.is_dir(), "directory rename did not succeed");
                fs::create_dir(&nested).unwrap();
                replaced = true;
            } else if replaced && entry.relative.starts_with("nested/") {
                children_emitted_after_replacement += 1;
            }
            Ok(())
        },
    );

    assert!(replaced, "nested child callback never ran");
    let error = result.unwrap_err();
    assert!(
        format!("{error:#}").contains("Index traversal parent changed during enumeration"),
        "unexpected walk error: {error:#}"
    );
    assert!(
        children_emitted_after_replacement < 999,
        "walk emitted entries from a later page after directory replacement"
    );
}

#[test]
fn bulk_walk_stops_on_cancellation_and_counts_an_acl_denial() {
    use std::process::Command;

    let temp = tempfile::tempdir().unwrap();
    let root = ntfs_root(&temp);
    assert!(crate::directory_page::fixed_ntfs(&root.path).unwrap());
    let blocked = root.path.join("blocked");
    fs::create_dir(&blocked).unwrap();
    create_file(&blocked.join("inside.txt"), b"not traversed");
    create_file(&root.path.join("visible.txt"), b"visible");

    let whoami = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    assert!(whoami.status.success());
    let whoami = String::from_utf8_lossy(&whoami.stdout);
    let (_, sid) = whoami.trim().rsplit_once(',').unwrap();
    let sid = sid.trim_matches('"');
    let deny = Command::new("icacls")
        .arg(&blocked)
        .arg("/deny")
        .arg(format!("*{sid}:(RD)"))
        .status()
        .unwrap();
    assert!(deny.success());

    let mut emitted = 0;
    let canceled = bulk::walk(
        &root,
        &Exclusions::default(),
        || false,
        |_| {
            emitted += 1;
            Ok(())
        },
    );
    let mut visible = Vec::new();
    let result = bulk::walk(
        &root,
        &Exclusions::default(),
        || true,
        |entry| {
            visible.push(entry.relative);
            Ok(())
        },
    );
    let restore = Command::new("icacls")
        .arg(&blocked)
        .args(["/remove:d"])
        .arg(format!("*{sid}"))
        .status()
        .unwrap();
    assert!(restore.success());

    assert!(canceled.is_err());
    assert_eq!(emitted, 0);
    let summary = result.unwrap();
    assert!(summary.inaccessible > 0);
    assert_eq!(visible, ["visible.txt"]);
}

#[test]
fn bulk_walk_indexes_listed_files_when_reading_contents_is_denied() {
    use std::process::Command;

    let temp = tempfile::tempdir().unwrap();
    let root = ntfs_root(&temp);
    assert!(crate::directory_page::fixed_ntfs(&root.path).unwrap());
    let file = root.path.join("content-denied.txt");
    create_file(&file, b"metadata remains available");

    let whoami = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .unwrap();
    assert!(whoami.status.success());
    let whoami = String::from_utf8_lossy(&whoami.stdout);
    let (_, sid) = whoami.trim().rsplit_once(',').unwrap();
    let sid = sid.trim_matches('"');
    let deny = Command::new("icacls")
        .arg(&file)
        .arg("/deny")
        .arg(format!("*{sid}:(RD)"))
        .status()
        .unwrap();
    assert!(deny.success());

    let content_open = fs::File::open(&file);
    let mut found = None;
    let walked = bulk::walk(
        &root,
        &Exclusions::default(),
        || true,
        |entry| {
            if entry.relative == "content-denied.txt" {
                found = Some((entry.identity, entry.meta));
            }
            Ok(())
        },
    );
    let restore = Command::new("icacls")
        .arg(&file)
        .args(["/remove:d"])
        .arg(format!("*{sid}"))
        .status()
        .unwrap();
    assert!(restore.success());

    assert_eq!(
        content_open.unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let summary = walked.unwrap();
    assert_eq!(summary.inaccessible, 0);
    let (identity, meta) = found.expect("walk omitted a listed file");
    let expected = current_entry(&root, "content-denied.txt", EntryKind::File).unwrap();
    assert_eq!(identity, expected.0);
    assert_eq!(meta, expected.1);
}

#[test]
fn bulk_walk_emits_junction_without_visiting_its_target() {
    use std::process::Command;

    let temp = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let root = ntfs_root(&temp);
    assert!(crate::directory_page::fixed_ntfs(&root.path).unwrap());
    create_file(&target.path().join("outside.txt"), b"outside root");
    let junction = root.path.join("junction");
    let create = Command::new("cmd")
        .args(["/D", "/C", "mklink", "/J"])
        .arg(&junction)
        .arg(target.path())
        .status()
        .unwrap();
    assert!(create.success());

    let mut entries = HashMap::new();
    let result = bulk::walk(
        &root,
        &Exclusions::default(),
        || true,
        |entry| {
            entries.insert(entry.relative.clone(), entry.kind);
            Ok(())
        },
    );
    fs::remove_dir(&junction).unwrap();
    result.unwrap();
    assert_eq!(entries.get("junction"), Some(&EntryKind::Symlink));
    assert!(!entries.contains_key("junction/outside.txt"));
}
