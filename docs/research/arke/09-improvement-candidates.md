# 09 改善候補

優先度は暫定。P0 はデータの安全性や常用を妨げる重大な穴、P1 は代替として重要、P2 は日常の改善、P3 は用途固有。難易度・保守は相対評価で、期間見積もりではない。G-ID の実装根拠は [08](08-gap-analysis.md) を参照。クレート内のパス表記は `src/` からの相対。

## I-01

**P0・部分成功と異常終了からの復旧（G-02/G-03/G-17）。** クロスボリューム移動のソース削除失敗では、コピー先と残存ソースを保持できる。現行の結果と journal を結び、完了・未実施・状態要確認を分け、該当する両方の場所を開けるようにする。先に再走査して照合し、原本を自動削除しない。Vim の計画・承認は維持され、手動で Explorer を開いて突き合わせる手間が減る。[F crates/fyler-fsops/src/apply.rs:1058–1100](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-fsops/src/apply.rs#L1058-L1100) [F crates/fyler-app/src/undo_journal.rs:124–165](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-app/src/undo_journal.rs#L124-L165)

- 案 A は `CommitReport` に構造化された段階・パス・復旧アクションを追加し、既存マニフェストを読み取り専用の起動時ビューへ。変更が限られる一方、既存 journal だけでは crash の段階を完全に復元できない。案 B はコピー公開とソース削除の前後に永続チェックポイントを増やす。追跡性は上がるが、flush の費用、旧 schema、クラッシュ窓、外部改変の照合が残る。A から着手。
- `fyler-core/report.rs`、`fyler-fsops/apply.rs,undo.rs`、`fyler-app/undo_journal.rs,pane_runtime.rs`、`fyler-gui/confirm.rs`。初段は新 API・ライブラリ不要。**難 高 / 保守 中 / 依存 なし。** 主リスクは復旧の誤判定と既存バックアップの喪失。受入条件はコピー後・源削除途中・強制終了後の三点で、成功分を破壊せず手順を示せること。

## I-02

**P1・操作履歴、進捗、停止と安全な再試行（G-02/G-03）。** 大きな操作やペインを移った後も、待機・実行・停止要求・停止済みと結果を確認できるようにする。既存の承認表示、処理順、Vim の編集モデルと共存する。USB などのために Explorer の操作画面へ移る必要が減る。[F crates/fyler-fsops/src/apply.rs:396–487](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-fsops/src/apply.rs#L396-L487) [A crates/app/src/op_queue.rs:46–133](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/op_queue.rs#L46-L133)

- 案 A は既存 worker にジョブ ID、進捗、結果を付け、`CopyFile2` を独立コピーへ選択導入。byte 進捗・停止が得られるが、フォールバックやメタデータに契約が要る。案 B は `IFileOperation` と sink の STA アダプター。Shell の衝突処理を活かせる一方、確認の重複・個別成否・undo の整合が難しい。まず A の履歴と項目単位の停止を出し、必要に応じ 1 ファイル中の停止へ。
- `fyler-core/report.rs`、`fyler-app/pane_runtime.rs,queue_stats.rs`、`fyler-fsops/apply.rs`、`fyler-gui/app.rs`。既存 `windows` の機能追加で検討可能。**難 高 / 保守 中〜高 / 依存 I-01 の結果モデル。** 再試行は現在の FS で再 preflight し別ジョブにする。最初の段階では依存のある計画の並列化と包括 redo は延期。

## I-03

**P1・Windows プロパティと拡張コマンド（G-08/G-13）。** 既存の右クリックとコマンドからプロパティ、Open With、必要な verb を開く。ACL や詳細情報の確認で Explorer の一覧を開き直す手間が減る。Neovim のマッピングは任意。[F crates/fyler-fsops/src/openwith.rs:22–125](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-fsops/src/openwith.rs#L22-L125) [A crates/app/src/properties.rs:843–855](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/properties.rs#L843-L855)

- 案 A は `ShellExecuteExW` の `properties` 等、必要な操作だけ明示的に公開。効果は早く、拡張すべては出せない。案 B は `IContextMenu2/3` と OLE STA、必要なら子ホスト。自由度が高い一方、HWND、メッセージ、所有権、32/64-bit や拡張の停止の扱いが増える。A を先行し、拡張頻度で B を判断。
- `fyler-fsops/openwith.rs,open.rs`、`fyler-app/pane_runtime.rs`、`fyler-gui/app.rs`。追加 API は既存 `windows` で検討。**難 低→高 / 保守 低→高 / 依存 なし。** 未保存行の拒否、長いパス、単体と選択複数、ハングから GUI が復帰できることを検証。

## I-04

**P1・USB / UNC の接続状態と復帰（G-10/G-16）。** ナビゲーション上の消失や offline を明示し、再接続・再走査・安全な取り出しを提供する。既存 baseline を読める表示に留める場合、編集や承認は再照合まで禁止。Explorer の「PC」やネットワーク画面に移る回数が減る。[F crates/fyler-app/src/save_flow.rs:1295–1315](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-app/src/save_flow.rs#L1295-L1315) [A crates/core/src/service.rs:400–456](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/core/src/service.rs#L400-L456)

- 案 A は既存の列挙と `notify` を使い再試行、ドライブ着脱を `WM_DEVICECHANGE`、取り出しを `CM_Request_Device_EjectW` で追加。案 B はさらに UNC 到達性・前回一覧・WNet ダイアログを加える。A は小さいが低速 SMB の可視化が薄く、B は誤判定、worker の滞留、認証と古い一覧の管理が増える。
- `fyler-fsops/drives.rs,watch.rs,scan.rs`、`fyler-app/pane_runtime.rs,save_flow.rs`、`fyler-gui/chrome.rs`。**難 中→高 / 保守 中 / 依存 なし。** ドライブレター再使用で旧計画を送らない、書き込み中の取り出しを抑える、遅い UNC の間もペイン操作が可能、を確認。

## I-05

**P1・内容を開く前の読み取り専用プレビュー（G-06/G-07）。** 選択中の画像・テキストを確認する専用コマンドまたは表示領域を設ける。カーソル、Visual 選択、buffer 文法は維持。画像整理や Downloads でビューアへの切り替えを減らす。[A crates/app/src/explorer/preview.rs:670–792](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/explorer/preview.rs#L670-L792) [F crates/fyler-gui/src/tree_view.rs:144–206](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-gui/src/tree_view.rs#L144-L206)

- 案 A は限定形式の Rust デコード、generation とバイト上限、代表画像だけキャッシュ。対応範囲は狭いが実装と故障範囲が明確。案 B は `IShellItemImageFactory` や Windows PDF を別 worker/ホストで利用。OS との近さと引き換えに COM/拡張の不調と GDI 解放コスト。A の静止画・テキストから開始。
- `fyler-fsops` の読取境界、`fyler-app/pane_runtime.rs`、`fyler-gui/app.rs`。既存の描画依存確認後に `image` 等を選定。**難 中 / 保守 中 / 依存 なし。** サイズ超過、壊れた入力、選択移動の古い結果、オンライン専用ファイルの暗黙取得を検証。

## I-06

**P2・外部アプリの仮想ファイルを取り込む（G-11）。** 実パスと同じ確認に接続し、添付のために一度 Explorer へ保存する往復を減らす。対象は `IDataObject` の `FileGroupDescriptorW/FileContents`。[A crates/platform/src/windows/virtual_drop.rs:1–83](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/platform/src/windows/virtual_drop.rs#L1-L83) [F crates/fyler-app/src/import_flow.rs:1](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-app/src/import_flow.rs#L1)

- 案 A は明示的な仮想ファイル貼り付けを OS/OLE worker から一時領域へ取り込み、既存 import を使う。試しやすいが一時容量が必要。案 B は GUI の drop target とストリーム連携。自然な UX だが HWND と eframe、COM apartment、失敗後の解放が難しい。
- `fyler-fsops/clipboard.rs,drag.rs`、`fyler-app/import_flow.rs`、`fyler-gui/app.rs`。`OleInitialize`・`IDataObject`、D&D は `RegisterDragDrop`。**難 高 / 保守 高 / 依存 I-01、進捗は I-02。** 出力名・サイズ上限・途中拒否・移動効果の誤報告を確認。

## I-07

**P2・検索スコープとファイル属性フィルター（G-05）。** 現在位置・現在ルート・登録場所から fuzzy 検索範囲を選び、拡張子/サイズ/日付を足す。Vim の `/` と既存 picker の役割を維持し、外部検索の頻度を減らす。[F crates/fyler-app/src/picker.rs:151–241](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-app/src/picker.rs#L151-L241) [A crates/app/src/explorer/filters.rs:275–361](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/explorer/filters.rs#L275-L361)

- 案 A は共有カタログのスコープとメタデータを拡張。速く導入しやすいが本文や未登録ドライブは別。案 B は Windows Search の利用または専用索引。広域を扱えるが索引範囲・鮮度・権限・配布に依存。まず A。
- `fyler-app/picker.rs`、`fyler-fsops/catalog.rs`、`fyler-core/search.rs`、picker UI。**難 中 / 保守 中 / 依存 なし。** カタログ容量、登録場所の跨り、情報の鮮度、結果上限を検証。

## I-08

**P2・ZIP 作成と展開の対応範囲（G-12）。** アプリ内で選択を ZIP にまとめ、対応外形式の扱いを明示。既存バッファと同じ選択を使い、日常の共有で Explorer へ戻る回数を減らす。[F crates/fyler-fsops/src/extract.rs:56–117](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-fsops/src/extract.rs#L56-L117) [A crates/core/src/archive.rs:441–583](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/core/src/archive.rs#L441-L583)

- 案 A は既存 `zip` への作成入口を追加。依存が小さいが形式は限定。案 B は OS/libarchive や外部ツールに対応形式を委譲。範囲は広いが OS 版、エラー形式、配布と検証が増える。
- `fyler-fsops/extract.rs` と圧縮の入出力、`fyler-app/extract_flow.rs`、GUI 確認。**難 中 / 保守 中 / 依存 I-01 の部分出力契約を再利用。** 一時ファイル・rename の公開手順、出力衝突、破損、解凍量と名前を検証。

## I-09

**P2・状態を伝える UI とアクセシビリティ（G-15/G-19）。** ツリー、選択、編集中、確認、進捗にラベル/状態を付け、現在の Vim キーに沿う操作一覧を拡張。マウスや読み上げ利用時に Explorer に切り替える理由を減らす。[A crates/ui/src/a11y.rs:39–120](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/ui/src/a11y.rs#L39-L120) [F crates/fyler-gui/src/tree_view.rs:144–206](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-gui/src/tree_view.rs#L144-L206)

- 案 A は eframe/egui の AccessKit 公開範囲を調査し、既存カスタム行へ意味付け。Vim の操作を保てるがランタイムの公開状況が条件。案 B はアクセシブルな読み取り専用一覧を別に提供。実装しやすい場合がある一方、編集できるツリー側の改善は残る。
- `fyler-gui/tree_view.rs,app.rs,confirm.rs`、`fyler-app` の状態。**難 中 / 保守 中 / 依存 なし。** Narrator/UIA、キーボードのみ、IME とフォーカス復帰、DPI 125/150% を受入確認。

## I-10

**P2・名付き作業場所と閲覧専用表示（G-04/G-06/G-09/G-19）。** 複数ペインを名前で切り替え、閲覧時のサイズ・分類表示を別コマンドで利用。再開や比較のための Explorer 窓を減らす。`session` の layout と stable ID を活かす。[F crates/fyler-app/src/session.rs:23–94](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-app/src/session.rs#L23-L94) [A crates/app/src/workspace/saved.rs:85–211](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/workspace/saved.rs#L85-L211)

- 案 A は既存セッションに名付きブックマークを足す。状態が小さい。案 B は読み取り専用の比較/詳細ビューを加える。選択と ID の同期費が増えるため、編集行を並べ替える方式とは別にする。
- `fyler-app/session.rs,pane_runtime.rs`、`fyler-core/window.rs`、`fyler-gui`。新 API 不要。**難 中 / 保守 中 / 依存 なし。** 無効な場所の復元とユーザー編集中の遷移を検証。

## I-11

**P3・非ファイルシステムの接続先（G-10）。** WPD の写真取り込み、SFTP/WebDAV の閲覧など、頻度がある場合に Explorer や専用クライアントへの切り替えを減らす。[A crates/remote/src/routing.rs:1](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/remote/src/routing.rs#L1) [A crates/remote/src/wpd.rs:1](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/remote/src/wpd.rs#L1)

- 案 A は読み取り専用の import 入口。リモートに接続する責務を局所化できる。案 B は一貫した backend として書き込み対応。編集の魅力を活かせるが、安定 ID・差分・認証・監視・undo の再定義が必要。
- `fyler-fsops` の接続アダプター、`fyler-app/import_flow.rs`、`fyler-gui`。WPD API、選定する SFTP/WebDAV クレート。**難 高 / 保守 高 / 依存 I-01、I-04、内容によって I-06。** 認証と一時出力、途切れたストリーム、読み取りのみの境界を検証。

## I-12

**P3・外部起動を既存窓へ届ける（G-14/G-18）。** 外部ランチャーや Explorer の追加 verb が fyler を開いたとき、既存作業に場所を追加する。ファイル整理の途中で別窓を探す手間を減らす。[F installer/fyler.iss:40–45](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/installer/fyler.iss#L40-L45) [A crates/app/src/platform/windows/folder_handler.rs:112–155](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/platform/windows/folder_handler.rs#L112-L155)

- 案 A は argv とユーザー単位の IPC、未保存ペインへの上書き防止。Windows 全体の既定値には依存しない。案 B は Folder の COM 登録と復元。対象範囲は広いが競合アプリ、管理環境、アンインストール、Windows 更新に影響される。A の利用から評価。
- `installer/fyler.iss`、`fyler-app/main.rs,pane_runtime.rs`、必要なら `fyler-fsops`。IPC は named pipe 等、B は COM と HKCU。**難 中→高 / 保守 中→高 / 依存 I-10 の窓・ペイン先契約を再利用。** 対象ユーザー、パス引数、同時起動、更新と復元を検証。
