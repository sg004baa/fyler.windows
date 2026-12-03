# fyler.windows 機能仕様横断レビュー

## 総合評価

**D-01〜D-09 はすべて採択され、Epic・共通契約・横断受入条件に反映済み。** Phase 0 ではペイン単位の Neovim を採用し、GUI と Operation Host の成立性を追加検証する。[方式判断](../architecture/07-architecture-decisions.md)21 件のうち 9 件は仕様判断を解決し、残り 12 件は全体設計 6 件・PoC 5 件・詳細設計 1 件に引き継ぐ。PoC 候補10件と横断受入シナリオ22件を設計・検証の入口とする。仕様判断が済んだ項目にも技術検証が残る。 [開発者決定](07-developer-decisions.md) [指摘と解決状況](01-findings.md)

| Critical | High | Medium | Low | 計 |
| ---: | ---: | ---: | ---: | ---: |
| 6 | 13 | 2 | 0 | 21 |

最優先は Dirty の引き継ぎと再適用防止、承認対象の保証、停止未確認時の排他。加えて、不可逆のごみ箱消去、ZIP 展開時の宛先保証、検索の権限境界、破損・アンインストール時の復旧資産保全を Phase 0 の方式比較・技術検証で優先する。 [REV-001](01-findings.md#rev-001) [REV-002](01-findings.md#rev-002) [REV-004](01-findings.md#rev-004) [REV-010](01-findings.md#rev-010) [REV-011](01-findings.md#rev-011) [REV-014](01-findings.md#rev-014) [REV-017](01-findings.md#rev-017)

## 対象・レビュー方法

- リポジトリ `sg004baa/fyler.windows`、ブランチ `docs/arke-research`、基準コミット `87e03841601cd998f047f9e70f42a2868a4653a0`。確認時のブランチ先端と一致。 [対象コミット](https://github.com/sg004baa/fyler.windows/tree/87e03841601cd998f047f9e70f42a2868a4653a0)
- 開発原則・採否・暫定工程と9 Epic すべてを読み、意思決定表と本文の確定・暫定・未決を照合した。通常系と、同時操作や外部変更、異常終了、切断・権限変更を組み合わせ、入力・承認・実行・結果・画面の所有者が変わる境界を確認した。 [開発原則](../README.md) [スコープ](../SCOPE.md) [暫定ロードマップ](../ROADMAP.md)
- Arke 調査 README・01〜10 章を参照し、Arke の `8409e9567846860eb143341475ddbcae424f4e23` の登録・Shell 操作等と、基準コミットの fyler の差分生成、保存、Neovim、journal、ZIP、配布実装の該当経路を静的に確認した。調査対象の fyler `b1cdaeeb08d677b13a474b50f1f74a72b455401c` から基準コミットまでの差分は仕様・調査資料。Arke 本体の AGPL-3.0-only と fyler 本体の MIT / Apache-2.0 選択式を踏まえ、設計比較の参照に用いた。 [Arke 調査一式](../../research/arke/README.md) [Arke の固定コミット](https://github.com/Koimsurai/Arke/tree/8409e9567846860eb143341475ddbcae424f4e23) [ライセンス比較](../../research/arke/10-license.md)
- Explorer のキーボード操作・MOTW 対応は Microsoft Support、Windows API と Neovim の保証範囲は各公式文書で確認した。実際の互換性と対象ビルドは PoC の判定対象にした。 [Explorer のキーボード操作](https://support.microsoft.com/en-gb/accessibility/windows/keyboard-shortcuts-in-windows) [Explorer のプレビュー制限](https://support.microsoft.com/en-us/servicing/os/windows/docs/2025/10/file-explorer-automatically-disables-the-preview-feature-for-files-downloaded-from-the-internet) [公式資料と PoC](04-poc-candidates.md)

### 確定200項目の確認範囲

意思決定表の ID を Epic ごとに起点にし、対応する仕様本文、他 Epic との接点、受入条件案を確認した。下表の観点は全項目を含む確認範囲。指摘は変更・検証が必要な箇所に絞った。

| Epic | 確定 ID | 件数 | 横断照合の観点 |
| --- | --- | ---: | --- |
| [01](../epics/01-file-operation-reliability.md) | A–E、F–G、H–I | 9 | undo の順序・保管、再試行の再承認、部分成功・復旧 |
| [02](../epics/02-job-management.md) | J–K、L–M、N–Q、R–S | 10 | 進捗の根拠、取消、承認待ち・別作業・終了、履歴と入口 |
| [03](../epics/03-windows-shell-integration.md) | A–F、G–J、K–N、O–R | 18 | 操作主体と Dirty 制限、標準 UI の呼出し、アイコンと鮮度、拡張隔離 |
| [04](../epics/04-explorer-replacement.md) | A–I、J–L、M–O、P–T、U–Y | 25 | 登録と復元、Win+E、寿命、表示先、CLI・明示要求・IPC と障害復帰 |
| [05](../epics/05-preview-system.md) | A–G、H–K、L–O、P–R、S–Y | 25 | 表示とフォーカス、形式・資源上限、Dirty・切断・鮮度、信頼境界 |
| [06](../epics/06-search-and-filtering.md) | A–F、G–N、O–S、T–W、X–Z | 26 | コマンドとスコープ、索引の権限と鮮度、属性射影と編集、結果操作・上限 |
| [07](../epics/07-workspace-management.md) | A–J、K–P、Q–V、W–Y | 25 | タブとペイン、編集・ジョブ・復旧の寿命、ワークスペース、別窓と永続化 |
| [08](../epics/08-storage-resilience.md) | A–J、K–R、S–W、X–AD | 30 | 同一性と着脱、取り出しと排他、SMB と認証、非同期・結果不明 |
| [09](../epics/09-file-management-utilities.md) | A–G、H–O、P–Z、AA–AF | 32 | ごみ箱の表示・復元・消去、圧縮入出力、公開点、既存展開の共通契約 |
| **計** | | **200** | |

[採否の照合](06-roadmap-review.md#スコープの照合) では採用30・保留15・不採用7を確認した。ごみ箱の完全削除・消去と既存 ZIP 展開の品質強化は明示され、複数形式展開・内部閲覧は保留の範囲にある。実ファイル受け渡しなどの既存フロー、保全と後方互換性の境界を D-08・D-09 と棚卸しに反映した。匿名フィードバックの廃止は未決。 [既存ワークフロー](08-existing-workflows.md)

## 未検証事項と制約

実機操作、ビルド、PoC・性能測定は未実施。Windows ビルド別のフォルダ登録・Win+E、拡張と標準 UI の互換性、複数ごみ箱復元の結果、USB/SMB での同一性・停止、通常権限の索引性能、複数窓での Neovim の状態とフォーカス、電源断を含む耐久性、ZIP のクラッシュ境界を検証候補にした。現行コードと Arke の確認は該当経路に限る。 [PoC 候補](04-poc-candidates.md) [横断受入条件](05-acceptance-test-gaps.md)

## 成果物

| 文書 | 内容 |
| --- | --- |
| [01 指摘一覧](01-findings.md) | 21 件の発生根拠・解決状況・残る作業 |
| [02 共通契約](02-cross-cutting-contracts.md) | 決定後の横断契約と設計上の論点 |
| [03 全体設計の論点](03-architecture-questions.md) | 設計時の制約と比較観点 |
| [04 PoC 候補](04-poc-candidates.md) | 公開契約と不確実性、実機での合否 |
| [05 横断受入条件](05-acceptance-test-gaps.md) | 横断シナリオと計測条件 |
| [06 スコープ・ロードマップ評価](06-roadmap-review.md) | 採否との照合、依存関係、暫定工程の到達条件 |
| [07 開発者決定](07-developer-decisions.md) | 採択された D-01〜D-09 と付随仕様 |
| [08 既存ワークフロー](08-existing-workflows.md) | 既存操作の継承・再設計・置換・廃止の棚卸し |
