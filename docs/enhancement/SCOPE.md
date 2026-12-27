# 開発スコープ（確定）

2026-12-01 の開発者の採否決定。全52項目：採用30、保留15、不採用7。ID は今後の仕様・Issue でも維持する。

- 採用：将来的な開発対象。新規実装だけでなく既存機能の品質強化を含む。
- 保留：今回の実装対象外。将来の追加を不必要に妨げないが、先回りした実装はしない。
- 不採用：今回の対象外。将来の実装を前提とする抽象化は原則行わない。Q04 は積極的な拡充を対象外とし、既存のアクセシビリティは損なわない。

## Windows統合

| ID | 機能 | 採否 | 担当 |
| --- | --- | --- | --- |
| W01 | OS標準コンテキストメニュー | 採用 | [Epic 03](epics/03-windows-shell-integration.md) |
| W02 | OS標準プロパティ | 採用 | [Epic 03](epics/03-windows-shell-integration.md) |
| W03 | 既定のフォルダハンドラー | 採用 | [Epic 04](epics/04-explorer-replacement.md) |
| W04 | Win+Eとの連携 | 採用 | [Epic 04](epics/04-explorer-replacement.md) |
| W05 | 既存ウィンドウへの起動委譲 | 採用 | [Epic 04](epics/04-explorer-replacement.md) |
| W06 | 仮想ファイルの受け取り | 保留 | — |
| W07 | ExplorerのQuick Accessとの連携 | 不採用 | — |
| W08 | ごみ箱の閲覧・単一/複数復元・完全削除・消去（元の親がない・照合不能の項目はスキップ。復元を取り消す操作は対象外） | 採用 | [Epic 09](epics/09-file-management-utilities.md) |

## ファイル操作

| ID | 機能 | 採否 | 担当 |
| --- | --- | --- | --- |
| F01 | バイト単位の操作進捗 | 採用 | [Epic 02](epics/02-job-management.md) |
| F02 | ファイル転送途中のキャンセル | 採用 | [Epic 02](epics/02-job-management.md) |
| F03 | バックグラウンドジョブ管理 | 採用 | [Epic 02](epics/02-job-management.md) |
| F04 | 操作履歴 | 採用 | [Epic 02](epics/02-job-management.md) |
| F05 | 複数段階のファイル操作undo | 採用 | [Epic 01](epics/01-file-operation-reliability.md) |
| F06 | ファイル操作redo | 保留 | — |
| F07 | 失敗した操作の再試行 | 採用 | [Epic 01](epics/01-file-operation-reliability.md) |
| F08 | 部分成功・異常終了からの復旧 | 採用 | [Epic 01](epics/01-file-operation-reliability.md) |
| F09 | ZIP圧縮 | 採用 | [Epic 09](epics/09-file-management-utilities.md) |
| F10 | 複数形式の展開 | 保留 | — |
| F11 | アーカイブ内の閲覧 | 保留 | — |
| F12 | ペイン間のディレクトリ比較 | 保留 | — |
| F13 | ペイン間の同期 | 不採用 | — |

## 閲覧・プレビュー

| ID | 機能 | 採否 | 担当 |
| --- | --- | --- | --- |
| V01 | テキストプレビュー | 採用 | [Epic 05](epics/05-preview-system.md) |
| V02 | 画像プレビュー | 採用 | [Epic 05](epics/05-preview-system.md) |
| V03 | PDFプレビュー | 採用 | [Epic 05](epics/05-preview-system.md) |
| V04 | Officeプレビュー | 保留 | — |
| V05 | 動画・音声プレビュー | 不採用 | — |
| V06 | 画像サムネイル | 保留 | — |
| V07 | Windows標準ファイルアイコン | 採用 | [Epic 03](epics/03-windows-shell-integration.md) |
| V08 | アイコン・グリッド表示モード | 不採用 | — |
| V09 | 詳細表示・メタデータ列の拡充 | 保留 | — |

## 検索・ナビゲーション

| ID | 機能 | 採否 | 担当 |
| --- | --- | --- | --- |
| N01 | 検索スコープの拡張 | 採用 | [Epic 06](epics/06-search-and-filtering.md) |
| N02 | PC全体の高速ファイル検索 | 採用 | [Epic 06](epics/06-search-and-filtering.md) |
| N03 | ファイル内容検索 | 保留 | — |
| N04 | ファイル属性フィルター | 採用 | [Epic 06](epics/06-search-and-filtering.md) |
| N05 | タブ | 採用 | [Epic 07](epics/07-workspace-management.md) |
| N06 | 名前付きワークスペース | 採用 | [Epic 07](epics/07-workspace-management.md) |
| N07 | パンくずリスト | 保留 | — |
| N08 | Home画面 | 保留 | — |
| N09 | コマンドパレット | 保留 | — |

## ストレージ・接続先

| ID | 機能 | 採否 | 担当 |
| --- | --- | --- | --- |
| S01 | USB着脱の自動検知 | 採用 | [Epic 08](epics/08-storage-resilience.md) |
| S02 | USBの安全な取り出し | 採用 | [Epic 08](epics/08-storage-resilience.md) |
| S03 | UNC・SMB切断時の復帰 | 採用 | [Epic 08](epics/08-storage-resilience.md) |
| S04 | ネットワークドライブ管理 | 保留 | — |
| S05 | クラウドファイルの状態管理 | 保留 | — |
| S06 | WPD・MTP対応 | 保留 | — |
| S07 | SFTP対応 | 不採用 | — |
| S08 | WebDAV対応 | 不採用 | — |

## 品質・堅牢性

| ID | 機能 | 採否 | 担当 |
| --- | --- | --- | --- |
| Q01 | Shell拡張のプロセス分離 | 採用 | [Epic 03](epics/03-windows-shell-integration.md) |
| Q02 | 低速I/OによるUI停止の防止 | 採用 | [Epic 08](epics/08-storage-resilience.md) |
| Q03 | 設定・セッション破損時の復旧強化 | 採用 | 横断 |
| Q04 | アクセシビリティの拡充 | 不採用 | — |
| Q05 | 起動・描画・I/Oの性能計測 | 採用 | 横断 |

Epic 09 の詳細仕様確定に伴い W08 の範囲を完全削除・ごみ箱消去まで拡張する。既存 ZIP 展開は Epic 09 で共通ジョブ・復旧契約へ統合する。既存機能の品質強化であり、52項目の採否件数は変更しない。F10・F11 は引き続き保留。

既存の基本ワークフローは [D-09](review/07-developer-decisions.md#d-09) に従い、[棚卸し](review/08-existing-workflows.md) に記録する。既存の OneDrive 表示は S05 の新規採用に含めず、実ファイルの受け渡しは W06 の仮想ファイル受信と区別する。

採否は [調査資料](../research/arke/README.md) に基づく開発者の決定であり、調査資料の改善候補 ID と一対一ではない。
