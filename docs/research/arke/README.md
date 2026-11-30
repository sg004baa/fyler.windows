# Arke と fyler.windows の実装比較

Windows Explorer に戻る回数を減らすため、Arke の操作・OS 統合・失敗時の挙動を調べ、fyler.windows の Neovim 操作とバッファ編集を活かせる改善を整理した。優先度は本調査の提案で、採否と実装順は開発者が決める。

| 対象 | ブランチ | コミット | Cargo バージョン・取得元 |
| --- | --- | --- | --- |
| Arke | `main` | `8409e9567846860eb143341475ddbcae424f4e23` | 0.10.3。公開リポジトリを一時ディレクトリに shallow clone。[A Cargo.toml:1–25](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/Cargo.toml#L1-L25) |
| fyler.windows | `main` | `b1cdaeeb08d677b13a474b50f1f74a72b455401c` | 0.2.1。指定されたローカルディレクトリは調査開始時に空で、公開リポジトリを一時ディレクトリに shallow clone。[F Cargo.toml:1–17](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/Cargo.toml#L1-L17) |

2026-12-01（JST）時点のソース比較。README の記載を入口に、UI イベント、状態管理、OS 呼び出し、エラー経路、テストと CI 定義を確認した。根拠リンクは上記コミットの行を指す。各章の表は実装を記述し、動作の見通しは「推定」、変更案は [09](09-improvement-candidates.md) に記載する。バイナリの起動、テスト実行、性能測定、レジストリ変更は今回の調査範囲外。［未確認］の項目にはコード調査の限界も含む。

## 主要な発見

- Arke は日常のファイル操作をアプリ内で完結させる入口を複数持つ。独自メニューから Shell 拡張、OS のプロパティ、外部アプリへの受け渡しに進める。拡張の問い合わせは既定で子プロセスに委譲し、タイムアウト時は該当ホストを終了する。[A crates/app/src/shell_host.rs:739–742](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/shell_host.rs#L739-L742) [A crates/app/src/shell_host.rs:975–1019](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/shell_host.rs#L975-L1019)
- Arke は Shell のファイル操作エンジンと、条件付きの高速コピー・ごみ箱処理を組み合わせる。専用の操作履歴とジョブキューは日常の復旧に役立つ設計だが、独自高速経路には OS 本来の動作との整合性を維持するコストがある。[A crates/platform/src/windows/fileops.rs:614–686](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/platform/src/windows/fileops.rs#L614-L686) [A crates/app/src/op_queue.rs:46–133](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/op_queue.rs#L46-L133) [A crates/app/src/explorer/ops.rs:74–152](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/explorer/ops.rs#L74-L152)
- fyler.windows の強みは、安定 ID を持つツリーを Neovim のバッファで編集し、複数の変更を計画として確認できること。ディレクトリの移動に伴う子パスを調整して順序付けし、外部変更で確認を無効化する。分割ペイン間転送、Git バッジ、日本語 IME、Visual Block も維持すべき資産。[F crates/fyler-pipeline/src/diff.rs:62–160](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-pipeline/src/diff.rs#L62-L160) [F crates/fyler-pipeline/src/diff.rs:298–367](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-pipeline/src/diff.rs#L298-L367) [F crates/fyler-app/src/save_flow.rs:1295–1348](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-app/src/save_flow.rs#L1295-L1348) [F crates/fyler-app/src/transfer_flow.rs:129–169](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-app/src/transfer_flow.rs#L129-L169) [F crates/fyler-gui/src/tree_view.rs:1286–1395](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/crates/fyler-gui/src/tree_view.rs#L1286-L1395) [F README.md:5–15](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/README.md#L5-L15)
- 現状の常用を制限しやすいのは、大きな操作の途中経過と停止点、部分成功や異常終了後の復旧、仮想ファイルを渡す外部アプリとの互換性、画像やドキュメントの確認を挟む作業、切断されたネットワークやリムーバブルドライブの扱い。各場面の判定と根拠は [07](07-explorer-replacement.md) に記載した。

## 優先的に検討する候補

1. [I-01](09-improvement-candidates.md#i-01) 部分成功・中断後にコピー先と残存ソースを追える復旧ビュー。クロスボリューム移動と異常終了を先に扱う（P0）。
2. [I-02](09-improvement-candidates.md#i-02) 操作履歴に進捗・停止・再試行を集約。既存の `CommitReport` と承認モデルを基礎にする（P1）。
3. [I-03](09-improvement-candidates.md#i-03) OS のプロパティと関連アプリへの入口を拡張し、Shell 拡張のホストは実需要に合わせて段階導入（P1）。
4. [I-04](09-improvement-candidates.md#i-04) USB の着脱と UNC の失敗から復帰できるナビゲーション（P1）。
5. [I-05](09-improvement-candidates.md#i-05) 読み取り専用のプレビューをファイル選択と連動（P1）。

## 調査文書

| 章 | 内容 |
| --- | --- |
| [01 機能一覧](01-feature-inventory.md) | 利用場面、入口、実装方式、制約 |
| [02 アーキテクチャ](02-architecture.md) | クレート、状態管理、スレッド、テスト、処理フロー |
| [03 Windows 統合](03-windows-integration.md) | Win32、COM、Shell、OS 側の登録 |
| [04 性能と応答性](04-performance.md) | 列挙、検索、描画、操作キュー、計測設計 |
| [05 堅牢性](05-robustness.md) | 失敗・キャンセル・undo・パス・破損 |
| [06 UI / UX](06-ui-ux.md) | 操作の発見、フォーカス、視認性、アクセシビリティ |
| [07 Explorer 代替](07-explorer-replacement.md) | 利用シナリオと Explorer に戻る境界 |
| [08 ギャップ一覧](08-gap-analysis.md) | 両アプリの実装状況、差分、根拠 |
| [09 改善候補](09-improvement-candidates.md) | 優先度、依存、実装案、採否の判断材料 |
| [10 ライセンス](10-license.md) | 本体、依存、配布物、再利用の条件 |

## 未検証事項

Windows 10/11 および x64/Arm64 の実動作、Explorer の全拡張・クラウドベンダーとの互換性、NTFS/exFAT/SMB の切断・権限・パス境界、Outlook 等の仮想ファイル、実機での UI Automation と読み上げ、起動・処理時間、メモリ増減、リリース成果物の全依存ライセンス。fyler.windows のローカルのブランチや未公開の変更は比較できていない。

fyler.windows の公開スナップショットでは、README が参照する docs/DESIGN.md は追跡されていなかった。アーキテクチャ比較は Cargo の境界と実装を根拠とした。配布に関しては、現行の nvim-rs 0.9.2 の LGPL v3 表記と確認事項も [10](10-license.md#既存配布で確認する依存) に記録した。 [F README.md:69](https://github.com/sg004baa/fyler.windows/blob/b1cdaeeb08d677b13a474b50f1f74a72b455401c/README.md#L69)