//! パイプラインの仕様テスト = M2以降のacceptance criteria。
//!
//! DESIGN.md「行フォーマット」「diff判定ルール」「validateで弾くもの」を
//! 実行可能な形に固定したもの。**実装したら `#[ignore]` を外して通すこと。**
//! テストの期待値を変える場合は、先にDESIGN.mdの該当ルールと矛盾しないか確認する。

use std::collections::HashSet;

use fyler_core::editor::EditorLine;
use fyler_core::plan::FsOperation;
use fyler_core::tree::{
    BaselineEntry, BaselineTree, DesiredEntry, DesiredTree, EditContext, EntryKind,
};
use fyler_core::validate::ValidateError;
use fyler_core::{EntryId, TreePath};
use fyler_pipeline::{diff, parse, validate};

// ---- ヘルパー ----

fn lines(texts: &[&str]) -> Vec<EditorLine> {
    texts.iter().map(|t| EditorLine::new(*t)).collect()
}

fn baseline(entries: &[(u64, &str, EntryKind)]) -> BaselineTree {
    let mut tree = BaselineTree::new("C:/test-root");
    for (id, path, kind) in entries {
        tree.insert(BaselineEntry {
            id: EntryId(*id),
            path: TreePath::parse(path),
            kind: *kind,
        });
    }
    tree
}

fn desired_entry(id: Option<u64>, path: &str, kind: EntryKind, line: usize) -> DesiredEntry {
    DesiredEntry {
        id: id.map(EntryId),
        path: TreePath::parse(path),
        kind,
        line,
    }
}

fn no_collapse() -> EditContext {
    EditContext::default()
}

fn collapsed(ids: &[u64]) -> EditContext {
    EditContext {
        projection: None,
        collapsed_dirs: ids.iter().copied().map(EntryId).collect::<HashSet<_>>(),
    }
}

// ---- parse(DESIGN.md「行フォーマット」の例そのまま) ----

#[test]
fn parse_design_doc_example() {
    let buf = lines(&[
        "/012 src/",
        "/013 	main.rs",
        "/014 	lib.rs",
        "新規ファイル.txt",
    ]);
    let parsed = parse::parse(&buf);

    assert_eq!(parsed.len(), 4);

    assert_eq!(parsed[0].id, Some(EntryId(12)));
    assert_eq!(parsed[0].indent_depth, 0);
    assert_eq!(parsed[0].name, "src");
    assert!(parsed[0].is_dir);

    assert_eq!(parsed[1].id, Some(EntryId(13)));
    assert_eq!(parsed[1].indent_depth, 1);
    assert_eq!(parsed[1].name, "main.rs");
    assert!(!parsed[1].is_dir);

    // IDのない行 = CREATE候補
    assert_eq!(parsed[3].id, None);
    assert!(!parsed[3].id_broken);
    assert_eq!(parsed[3].name, "新規ファイル.txt");
}

#[test]
fn parse_skips_empty_lines_but_keeps_line_numbers() {
    let buf = lines(&["/001 a.txt", "", "   ", "/002 b.txt"]);
    let parsed = parse::parse(&buf);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].line, 0);
    assert_eq!(parsed[1].line, 3); // 空行スキップ後も元の行番号
}

#[test]
fn parse_flags_broken_id_prefix() {
    // 「/0だけ残っている等」(DESIGN.md)
    let buf = lines(&["/0", "/12x foo.txt"]);
    let parsed = parse::parse(&buf);
    assert!(parsed.iter().all(|p| p.id_broken));
}

#[test]
fn to_desired_tree_builds_nested_paths() {
    let buf = lines(&["/012 src/", "/013 	main.rs", "新規.txt"]);
    let tree = parse::to_desired_tree(&parse::parse(&buf)).unwrap();

    assert_eq!(tree.entries.len(), 3);
    assert_eq!(tree.entries[0].path, TreePath::parse("src"));
    assert_eq!(tree.entries[0].kind, EntryKind::Dir);
    assert_eq!(tree.entries[1].path, TreePath::parse("src/main.rs"));
    assert_eq!(tree.entries[2].path, TreePath::parse("新規.txt"));
}

#[test]
fn to_desired_tree_rejects_broken_prefix_and_bad_indent() {
    // broken prefix → 保存中断
    let buf = lines(&["/0"]);
    let errors = parse::to_desired_tree(&parse::parse(&buf)).unwrap_err();
    assert!(matches!(
        errors[0],
        ValidateError::BrokenIdPrefix { line: 0 }
    ));

    // 親を飛ばした深いインデント → InvalidIndent
    let buf = lines(&["/001 a/", "/002 		too_deep.txt"]); // depth 0 → depth 2
    let errors = parse::to_desired_tree(&parse::parse(&buf)).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidateError::InvalidIndent { line: 1 }))
    );

    // expandtab等でtabインデントがスペース化した行は、名前へ畳み込まずInvalidIndent。
    let buf = lines(&["/001 a/", "/002   spaced.txt"]);
    let errors = parse::to_desired_tree(&parse::parse(&buf)).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidateError::InvalidIndent { line: 1 }))
    );
}

// ---- validate(DESIGN.md「validateで弾くもの」) ----

#[test]
fn validate_rejects_duplicate_names_in_same_dir() {
    let base = baseline(&[]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(None, "a.txt", EntryKind::File, 0),
            desired_entry(None, "a.txt", EntryKind::File, 1),
        ],
    };
    let errors = validate::validate(&base, &desired, &no_collapse());
    assert!(errors.iter().any(|e| matches!(
        e,
        ValidateError::DuplicateName { path } if *path == TreePath::parse("a.txt")
    )));
}

#[test]
fn validate_rejects_windows_naming_violations() {
    let base = baseline(&[]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(None, "a<b.txt", EntryKind::File, 0), // 予約文字
            desired_entry(None, "CON.txt", EntryKind::File, 1), // 予約名(拡張子付き)
            desired_entry(None, "name.", EntryKind::File, 2),   // 末尾ピリオド
            desired_entry(None, "name ", EntryKind::File, 3),   // 末尾スペース
        ],
    };
    let errors = validate::validate(&base, &desired, &no_collapse());
    assert!(errors.iter().any(|e| matches!(
        e,
        ValidateError::ReservedChar {
            line: 0,
            ch: '<',
            ..
        }
    )));
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidateError::ReservedName { line: 1, .. }))
    );
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidateError::InvalidTrailing { line: 2, .. }))
    );
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidateError::InvalidTrailing { line: 3, .. }))
    );
}

#[test]
fn validate_rejects_id_prefixed_empty_name_from_parser() {
    // `/001 ` はID付きの既存行を空名へrenameした状態。
    // parse/to_desired_treeで推測補完せず、validateで明示的に保存中断する。
    let base = baseline(&[(1, "old.txt", EntryKind::File)]);
    let desired = parse::to_desired_tree(&parse::parse(&lines(&["/001 "])))
        .expect("empty names are a validate-level error, not a parse error");

    let errors = validate::validate(&base, &desired, &no_collapse());

    assert!(
        errors
            .iter()
            .any(|e| matches!(e, ValidateError::EmptyName { line: 0 }))
    );
}

#[test]
fn validate_rejects_two_file_name_swap_before_plan_building() {
    // a→b と b→a をそのまま実FSへ投げると最初のMove先が既存パスに衝突する。
    // diff/applyで非実行可能planにせず、validate段階で循環として保存中断する。
    let base = baseline(&[(1, "a.txt", EntryKind::File), (2, "b.txt", EntryKind::File)]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "b.txt", EntryKind::File, 0),
            desired_entry(Some(2), "a.txt", EntryKind::File, 1),
        ],
    };

    let errors = validate::validate(&base, &desired, &no_collapse());

    assert!(errors.iter().any(|e| matches!(
        e,
        ValidateError::MoveCycle { path }
            if *path == TreePath::parse("a.txt") || *path == TreePath::parse("b.txt")
    )));
}

#[test]
fn validate_accepts_clean_tree() {
    let base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/main.rs", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "src", EntryKind::Dir, 0),
            desired_entry(Some(2), "src/main.rs", EntryKind::File, 1),
        ],
    };
    assert!(validate::validate(&base, &desired, &no_collapse()).is_empty());
}

#[test]
fn validate_rejects_case_fold_duplicate_when_rename_collides_with_existing_name() {
    // Windowsの既定はcase-insensitiveのため、`bar.txt → foo.txt` のrenameは
    // 既存の `Foo.txt` と同名扱いになり、applyのrenameが黙って上書きし得る。
    let base = baseline(&[
        (1, "Foo.txt", EntryKind::File),
        (2, "bar.txt", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "Foo.txt", EntryKind::File, 0),
            desired_entry(Some(2), "foo.txt", EntryKind::File, 1),
        ],
    };

    let errors = validate::validate(&base, &desired, &no_collapse());

    assert!(errors.iter().any(|e| matches!(
        e,
        ValidateError::DuplicateName { path } if *path == TreePath::parse("foo.txt")
    )));
}

#[test]
fn validate_rejects_case_fold_duplicate_when_new_line_collides_with_existing_name() {
    // IDなしの新規行(Create)でも、既存エントリとのfold一致は着地時に衝突する。
    let base = baseline(&[(1, "Foo.txt", EntryKind::File)]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "Foo.txt", EntryKind::File, 0),
            desired_entry(None, "foo.txt", EntryKind::File, 1),
        ],
    };

    let errors = validate::validate(&base, &desired, &no_collapse());

    assert!(errors.iter().any(|e| matches!(
        e,
        ValidateError::DuplicateName { path } if *path == TreePath::parse("foo.txt")
    )));
}

#[test]
fn validate_accepts_unmoved_case_fold_pair_from_case_sensitive_directory() {
    // WSL等のcase-sensitiveディレクトリでは `Foo.txt` と `foo.txt` が実在し得る。
    // 両方ともbaselineから動いていなければ、既存ツリーの保存を妨げない。
    let base = baseline(&[
        (1, "Foo.txt", EntryKind::File),
        (2, "foo.txt", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "Foo.txt", EntryKind::File, 0),
            desired_entry(Some(2), "foo.txt", EntryKind::File, 1),
        ],
    };

    assert!(validate::validate(&base, &desired, &no_collapse()).is_empty());
}

// ---- diff(DESIGN.md「diff判定ルール」) ----

#[test]
fn diff_unchanged_tree_yields_empty_plan() {
    let base = baseline(&[(1, "a.txt", EntryKind::File)]);
    let desired = DesiredTree {
        entries: vec![desired_entry(Some(1), "a.txt", EntryKind::File, 0)],
    };
    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");
    assert!(plan.is_empty());
}

#[test]
fn diff_rename_is_move_with_same_parent() {
    // M2のゴール: 「iでrenameを書いて:wするとダイアログに RENAME a → b が出る」
    let base = baseline(&[(1, "a.txt", EntryKind::File)]);
    let desired = DesiredTree {
        entries: vec![desired_entry(Some(1), "b.txt", EntryKind::File, 0)],
    };
    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");
    assert_eq!(
        plan.ops,
        vec![FsOperation::Move {
            id: EntryId(1),
            from: TreePath::parse("a.txt"),
            to: TreePath::parse("b.txt"),
        }]
    );
}

#[test]
fn diff_missing_id_is_delete_and_new_line_is_create() {
    let base = baseline(&[(1, "old.txt", EntryKind::File)]);
    let desired = DesiredTree {
        entries: vec![desired_entry(None, "new.txt", EntryKind::File, 0)],
    };
    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");
    assert!(plan.ops.contains(&FsOperation::Create {
        path: TreePath::parse("new.txt"),
        kind: EntryKind::File,
    }));
    assert!(plan.ops.contains(&FsOperation::Delete {
        id: EntryId(1),
        path: TreePath::parse("old.txt"),
    }));
    assert_eq!(plan.ops.len(), 2);
}

#[test]
fn diff_move_to_other_directory() {
    let base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/main.rs", EntryKind::File),
        (3, "dst", EntryKind::Dir),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "src", EntryKind::Dir, 0),
            desired_entry(Some(3), "dst", EntryKind::Dir, 1),
            desired_entry(Some(2), "dst/main.rs", EntryKind::File, 2),
        ],
    };
    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");
    assert_eq!(
        plan.ops,
        vec![FsOperation::Move {
            id: EntryId(2),
            from: TreePath::parse("src/main.rs"),
            to: TreePath::parse("dst/main.rs"),
        }]
    );
}

#[test]
fn diff_duplicated_id_is_copy() {
    // yy → p: baselineと同一パスの行が元位置、残りがCOPY
    let base = baseline(&[(1, "a.txt", EntryKind::File)]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "a.txt", EntryKind::File, 0),
            desired_entry(Some(1), "b.txt", EntryKind::File, 1),
        ],
    };
    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");
    assert_eq!(
        plan.ops,
        vec![FsOperation::Copy {
            src: EntryId(1),
            from: TreePath::parse("a.txt"),
            to: TreePath::parse("b.txt"),
        }]
    );
}

#[test]
fn diff_collapsed_dir_moves_as_one_op_and_children_are_not_deleted() {
    // collapsedなディレクトリの子孫はバッファに現れないが、DELETEではない。
    // rename/moveは子孫ごと = planには親1件のみ。
    let base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/main.rs", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![desired_entry(Some(1), "lib", EntryKind::Dir, 0)],
    };
    let plan =
        diff::build_plan(&base, &desired, &collapsed(&[1])).expect("plan must be executable");
    assert_eq!(
        plan.ops,
        vec![FsOperation::Move {
            id: EntryId(1),
            from: TreePath::parse("src"),
            to: TreePath::parse("lib"),
        }]
    );
}

#[test]
fn diff_incomplete_dir_hides_missing_descendants_without_deletes() {
    let mut base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/main.rs", EntryKind::File),
    ]);
    base.mark_incomplete(
        TreePath::parse("src"),
        fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
    );
    let desired = DesiredTree {
        entries: vec![desired_entry(Some(1), "src", EntryKind::Dir, 0)],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).unwrap();

    assert!(plan.is_empty());
}

#[test]
fn validate_treats_incomplete_descendants_as_hidden_existing_entries() {
    let mut base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/main.rs", EntryKind::File),
        (3, "outside.rs", EntryKind::File),
    ]);
    base.mark_incomplete(
        TreePath::parse("src"),
        fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
    );
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "src", EntryKind::Dir, 0),
            desired_entry(Some(3), "src/main.rs", EntryKind::File, 1),
        ],
    };

    let errors = validate::validate(&base, &desired, &no_collapse());

    assert!(errors.contains(&ValidateError::DuplicateName {
        path: TreePath::parse("src/main.rs"),
    }));
}

#[test]
fn diff_rejects_rename_and_delete_of_incomplete_directory() {
    let mut base = baseline(&[(1, "blocked", EntryKind::Dir)]);
    base.mark_incomplete(
        TreePath::parse("blocked"),
        fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
    );
    let renamed = DesiredTree {
        entries: vec![desired_entry(Some(1), "renamed", EntryKind::Dir, 0)],
    };

    for desired in [renamed, DesiredTree::default()] {
        let errors = diff::build_plan(&base, &desired, &no_collapse()).unwrap_err();
        assert!(errors.contains(&ValidateError::IncompleteDirectory {
            path: TreePath::parse("blocked"),
        }));
    }
}

#[test]
fn diff_rejects_create_inside_incomplete_directory() {
    let mut base = baseline(&[(1, "blocked", EntryKind::Dir)]);
    base.mark_incomplete(
        TreePath::parse("blocked"),
        fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
    );
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "blocked", EntryKind::Dir, 0),
            desired_entry(None, "blocked/new.txt", EntryKind::File, 1),
        ],
    };

    let errors = diff::build_plan(&base, &desired, &no_collapse()).unwrap_err();

    assert!(errors.contains(&ValidateError::IncompleteDirectory {
        path: TreePath::parse("blocked"),
    }));
}

#[test]
fn diff_rejects_deleting_ancestor_that_contains_incomplete_directory() {
    let mut base = baseline(&[
        (1, "parent", EntryKind::Dir),
        (2, "parent/blocked", EntryKind::Dir),
    ]);
    base.mark_incomplete(
        TreePath::parse("parent/blocked"),
        fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
    );

    let errors = diff::build_plan(&base, &DesiredTree::default(), &no_collapse()).unwrap_err();

    assert!(errors.contains(&ValidateError::IncompleteDirectory {
        path: TreePath::parse("parent"),
    }));
}

#[test]
fn diff_allows_operations_outside_incomplete_range() {
    let mut base = baseline(&[
        (1, "blocked", EntryKind::Dir),
        (2, "safe.txt", EntryKind::File),
    ]);
    base.mark_incomplete(
        TreePath::parse("blocked"),
        fyler_core::scanwarn::ScanErrorKind::PermissionDenied,
    );
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "blocked", EntryKind::Dir, 0),
            desired_entry(Some(2), "renamed.txt", EntryKind::File, 1),
            desired_entry(None, "created.txt", EntryKind::File, 2),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).unwrap();

    assert!(plan.ops.contains(&FsOperation::Move {
        id: EntryId(2),
        from: TreePath::parse("safe.txt"),
        to: TreePath::parse("renamed.txt"),
    }));
    assert!(plan.ops.contains(&FsOperation::Create {
        path: TreePath::parse("created.txt"),
        kind: EntryKind::File,
    }));
}

#[test]
fn diff_expanded_dir_missing_children_are_deleted() {
    // 展開中(collapsedでない)ディレクトリの子孫がバッファから消えていればDELETE
    let base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/main.rs", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![desired_entry(Some(1), "src", EntryKind::Dir, 0)],
    };
    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");
    assert_eq!(
        plan.ops,
        vec![FsOperation::Delete {
            id: EntryId(2),
            path: TreePath::parse("src/main.rs"),
        }]
    );
}

#[test]
fn diff_expanded_dir_rename_moves_parent_only_not_descendants() {
    // 展開中でもディレクトリrenameは実FSの親Move 1件で子孫を連れて動く。
    // 子ファイル/孫ファイルのMoveを重複発行すると、親Move後に元パスが消えて実行不能になる。
    let base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/main.rs", EntryKind::File),
        (3, "src/nested", EntryKind::Dir),
        (4, "src/nested/lib.rs", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "lib", EntryKind::Dir, 0),
            desired_entry(Some(2), "lib/main.rs", EntryKind::File, 1),
            desired_entry(Some(3), "lib/nested", EntryKind::Dir, 2),
            desired_entry(Some(4), "lib/nested/lib.rs", EntryKind::File, 3),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");

    assert_eq!(
        plan.ops,
        vec![FsOperation::Move {
            id: EntryId(1),
            from: TreePath::parse("src"),
            to: TreePath::parse("lib"),
        }]
    );
}

#[test]
fn diff_delete_create_same_path_orders_delete_before_create() {
    // 既存IDを消して同名の新規行を作る置換は、Create→Deleteでは既存パスに衝突する。
    // 実行可能なplanとして、古いIDを先に削除してから同じパスを作成する。
    let base = baseline(&[(1, "same.txt", EntryKind::File)]);
    let desired = DesiredTree {
        entries: vec![desired_entry(None, "same.txt", EntryKind::File, 0)],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");

    assert_eq!(
        plan.ops,
        vec![
            FsOperation::Delete {
                id: EntryId(1),
                path: TreePath::parse("same.txt"),
            },
            FsOperation::Create {
                path: TreePath::parse("same.txt"),
                kind: EntryKind::File,
            },
        ]
    );
}

#[test]
fn diff_deletes_child_before_moving_parent_directory() {
    // 子を削除しつつ親ディレクトリをrenameする場合、親Moveを先に実行すると
    // 削除対象の旧パス(src/remove.txt)が消える。子Deleteを先に出せばそのまま実行できる。
    let base = baseline(&[
        (1, "src", EntryKind::Dir),
        (2, "src/remove.txt", EntryKind::File),
        (3, "src/keep.txt", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "lib", EntryKind::Dir, 0),
            desired_entry(Some(3), "lib/keep.txt", EntryKind::File, 1),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");

    assert_eq!(
        plan.ops,
        vec![
            FsOperation::Delete {
                id: EntryId(2),
                path: TreePath::parse("src/remove.txt"),
            },
            FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("src"),
                to: TreePath::parse("lib"),
            },
        ]
    );
}

#[test]
fn diff_renames_child_at_pre_move_path_before_moving_parent_directory() {
    // 親ディレクトリrenameと子のrenameを同時に書いた場合、子のMove先を
    // 移動前座標(dir/b.txt)へ巻き戻し、親Move(dir → lib)より先に実行する。
    // 巻き戻さないと移動先 lib/ がまだ存在せず、親Moveを先にすると
    // 移動元 dir/a.txt が消えて、どちらの順序でも実行不能になる。
    let base = baseline(&[
        (1, "dir", EntryKind::Dir),
        (2, "dir/a.txt", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "lib", EntryKind::Dir, 0),
            desired_entry(Some(2), "lib/b.txt", EntryKind::File, 1),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");

    let child_rename = plan
        .ops
        .iter()
        .position(|op| {
            *op == FsOperation::Move {
                id: EntryId(2),
                from: TreePath::parse("dir/a.txt"),
                to: TreePath::parse("dir/b.txt"),
            }
        })
        .expect("child rename must target the pre-move path");
    let parent_move = plan
        .ops
        .iter()
        .position(|op| {
            *op == FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("dir"),
                to: TreePath::parse("lib"),
            }
        })
        .expect("parent directory move must be planned");
    assert!(
        child_rename < parent_move,
        "child rename must run before the parent directory move: {:?}",
        plan.ops
    );
    assert_eq!(plan.ops.len(), 2);
}

#[test]
fn diff_creates_new_child_at_pre_move_path_before_moving_parent_directory() {
    // 親ディレクトリrename + 配下への新規行は、Create先を移動前座標
    // (dir/new.txt)へ巻き戻し、親Moveより先に実行する。親Moveが後から
    // 成果物ごと最終位置(lib/new.txt)へ動かす。
    let base = baseline(&[(1, "dir", EntryKind::Dir)]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "lib", EntryKind::Dir, 0),
            desired_entry(None, "lib/new.txt", EntryKind::File, 1),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");

    let create = plan
        .ops
        .iter()
        .position(|op| {
            *op == FsOperation::Create {
                path: TreePath::parse("dir/new.txt"),
                kind: EntryKind::File,
            }
        })
        .expect("create must target the pre-move path");
    let parent_move = plan
        .ops
        .iter()
        .position(|op| {
            *op == FsOperation::Move {
                id: EntryId(1),
                from: TreePath::parse("dir"),
                to: TreePath::parse("lib"),
            }
        })
        .expect("parent directory move must be planned");
    assert!(
        create < parent_move,
        "create must run before the parent directory move: {:?}",
        plan.ops
    );
    assert_eq!(plan.ops.len(), 2);
}

#[test]
fn diff_expanded_dir_copy_emits_parent_copy_only_not_descendants() {
    // 展開済みディレクトリブロックのyy→p複製では、親CopyのFS再帰コピーが
    // 子孫も複製する。子孫の個別Copyを重ねると同一パスへの二重コピーになる。
    let base = baseline(&[
        (1, "dir", EntryKind::Dir),
        (2, "dir/a.txt", EntryKind::File),
    ]);
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "dir", EntryKind::Dir, 0),
            desired_entry(Some(2), "dir/a.txt", EntryKind::File, 1),
            desired_entry(Some(1), "dir2", EntryKind::Dir, 2),
            desired_entry(Some(2), "dir2/a.txt", EntryKind::File, 3),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &no_collapse()).expect("plan must be executable");

    assert_eq!(
        plan.ops,
        vec![FsOperation::Copy {
            src: EntryId(1),
            from: TreePath::parse("dir"),
            to: TreePath::parse("dir2"),
        }]
    );
}

fn unloaded_directory_baseline() -> BaselineTree {
    let mut tree = baseline(&[(1, "lazy", EntryKind::Dir), (2, "target", EntryKind::Dir)]);
    tree.mark_unloaded(TreePath::parse("lazy"));
    tree
}

#[test]
fn diff_unloaded_directory_rename_is_an_opaque_move() {
    let base = unloaded_directory_baseline();
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "renamed", EntryKind::Dir, 0),
            desired_entry(Some(2), "target", EntryKind::Dir, 1),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &collapsed(&[1])).unwrap();

    assert_eq!(
        plan.ops,
        [FsOperation::Move {
            id: EntryId(1),
            from: TreePath::parse("lazy"),
            to: TreePath::parse("renamed"),
        }]
    );
}

#[test]
fn diff_unloaded_directory_move_is_an_opaque_move() {
    let base = unloaded_directory_baseline();
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(2), "target", EntryKind::Dir, 0),
            desired_entry(Some(1), "target/lazy", EntryKind::Dir, 1),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &collapsed(&[1])).unwrap();

    assert_eq!(
        plan.ops,
        [FsOperation::Move {
            id: EntryId(1),
            from: TreePath::parse("lazy"),
            to: TreePath::parse("target/lazy"),
        }]
    );
}

#[test]
fn diff_unloaded_directory_delete_is_opaque_and_not_incomplete() {
    let base = unloaded_directory_baseline();
    let desired = DesiredTree {
        entries: vec![desired_entry(Some(2), "target", EntryKind::Dir, 0)],
    };

    let plan = diff::build_plan(&base, &desired, &collapsed(&[1])).unwrap();

    assert_eq!(
        plan.ops,
        [FsOperation::Delete {
            id: EntryId(1),
            path: TreePath::parse("lazy"),
        }]
    );
}

#[test]
fn diff_unloaded_directory_copy_is_an_opaque_copy() {
    let base = unloaded_directory_baseline();
    let desired = DesiredTree {
        entries: vec![
            desired_entry(Some(1), "lazy", EntryKind::Dir, 0),
            desired_entry(Some(2), "target", EntryKind::Dir, 1),
            desired_entry(Some(1), "target/lazy", EntryKind::Dir, 2),
        ],
    };

    let plan = diff::build_plan(&base, &desired, &collapsed(&[1])).unwrap();

    assert_eq!(
        plan.ops,
        [FsOperation::Copy {
            src: EntryId(1),
            from: TreePath::parse("lazy"),
            to: TreePath::parse("target/lazy"),
        }]
    );
}
