# Issue 104: ごみ箱からの復元結果の記録と復旧

Windows のごみ箱からの通常の復元は W08 に含む。復元した操作を取り消す機能は [W08-O](../epics/09-file-management-utilities.md) の対象外。通常一覧の削除・作成・改名等のファイル操作 undo、および未保存の Vim 編集の undo とは別の扱い。

- Host は承認した Shell 項目の解析 ID、復元前の通常ファイルの ID・属性、同じボリュームの元の親の実体を照合する。承認したごみ箱項目と物理パスが消え、同じ ID・属性の通常ファイルが確認済みの元の親へ戻った場合だけ、既存のジャーナルに証拠を同期する。
- 元の親が確認できる場合はハンドルを固定してから Windows Shell に渡す。既知の名前衝突・元の親消失は該当項目だけをスキップし、他の承認済み項目は継続する。上書きや別名、親の自動再作成へは切り替えない。結果不明になった実行はスキップとして扱わない。 元の親を新しく用意する場合は、通常のフォルダー作成を別途レビューしてから一覧を更新し、同じ Shell 項目の復元を新しく承認する。既存ファイルを別途移す場合も通常の操作として承認する。
- 結果が確定した復元は非 undo の履歴として通過する。復元前後の照合が破れた、または実行済みか確定できない場合は [D-03](07-developer-decisions.md#d-03) に従い、記録を保持して復旧確認を要する。自動再実行や同名別項目へのフォールバックはない。

既存の [IFileOperation::MoveItem](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-moveitem) 経路は宛先フォルダーの Shell 項目を取る。[フォルダー作成の確認を省くフラグ](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-setoperationflags) は、新しい実体の承認と元の親の照合を代替しない。

## 受入のための確認

- `cargo test --locked -p fyler-fsops --lib restore_evidence` は、生成した通常ファイル・親で、内容変更、置換、同じ実体が別の親に移った場合の拒否を確認する。
- `cargo test --locked -p fyler-app --bin fyler save_host::recycle::tests` は、生成したジャーナルで確定済み復元の通過、結果不明の停止、承認済み集合とスキップを確認する。Shell には触れない。
- 使い捨て NTFS で `cargo test --locked -p fyler-fsops --lib missing_parent_requires_a_fresh_review -- --ignored` を実行できる。元の親が消えたときは既知スキップ、同じパスを作り直しても旧承認は拒否、新しく親を確認した承認でも衝突はスキップ、と照合する。実際の Shell やごみ箱には触れない。
- Windows 受入では使い捨て VM の標準ユーザーと試験用 NTFS のみを使う。内容の異なる同名の生成ファイル 2 件の片方を選んで復元し、承認済みの項目だけが消えたこと、復元前後のファイルと親の ID、復元した内容、ジャーナルの証拠を照合する。衝突・親の消失・取消・置換では、他のファイルが無断で変わらず、結果の区分と記録が実際の結果に合うことを確認する。個人のごみ箱は使用しない。
