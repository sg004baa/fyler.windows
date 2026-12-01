# 既存ワークフロー棚卸し

[D-09](07-developer-decisions.md#d-09) に基づき、基準コミットの利用者向け操作を調査した。現行のコマンド・設定名は調査の手掛かり。受け入れでは継承する作業結果を検証する。対象は Windows の通常操作、補助機能、障害・配布時の操作。現行 README、設定・プライバシー文書を、コマンド登録、キー割当、GUI 操作、OS 連携、アンインストーラーの入口と突き合わせた。既存の RPC・GUI テストからも転送、クリップボード、IME、起動経路の扱いを確認した。実機では未検証。 [現行 README](../../../README.md) [設定](../../CONFIGURATION.md) [プライバシー](../../PRIVACY.md) [コマンド登録](../../../crates/fyler-engine-nvim/src/guard.rs) [キー割当](../../../crates/fyler-core/src/keymap.rs) [GUI 操作とテスト](../../../crates/fyler-gui/src/app.rs) [Neovim RPC テスト](../../../crates/fyler-engine-nvim/tests/headless_rpc.rs)

| 分類 | 扱い |
| --- | --- |
| Preserve（継承） | 基本操作・カスタマイズの目的を継承し、同等の作業結果を受入で確認する。 |
| Redesign（再設計） | 目的を維持し、操作方法・表示・永続化の方式を再設計する。 |
| Replace（置換） | 確定した新仕様や Windows 標準の経路で目的を満たす。 |
| Retire（廃止） | 開発者が明示承認し、理由・影響・代替手段を記録する。廃止候補は未決のまま管理する。 |

## 編集・ナビゲーション

| 現行のワークフロー | 分類 | 再設計後の扱い |
| --- | --- | --- |
| Neovim の Normal / Insert / Visual（行・ブロックを含む）/ Replace、検索・置換、カーソルや範囲選択、テキスト undo/redo | Preserve | キーボード中心で構造編集を行い、未保存の編集には Neovim の undo/redo を使える。FS の redo は F06 保留。 [AT-05、AT-13、AT-17](05-acceptance-test-gaps.md) |
| 一覧のバッファ編集による作成・改名・移動・コピー・削除、保存（現行 `:w`）、メニューから改名編集・削除マーク | Preserve | 編集と FS 変更を分け、保存と承認でまとめて適用できる。 [Epic 01](../epics/01-file-operation-reliability.md) [AT-17](05-acceptance-test-gaps.md) |
| 保存・転送・上書き・外部変更の確認、進捗と停止、実ファイル操作の undo、異常時の復旧 | Redesign | 共通ジョブ、統合履歴、LIFO と承認・保全契約へ接続。確認の詳細表示や部分成功 UI は設計する。 [Epic 01](../epics/01-file-operation-reliability.md) [Epic 02](../epics/02-job-management.md) |
| Insert / Replace / コマンドラインの日本語 IME、未確定文字列・候補・確定 | Preserve | カーソル位置で変換を扱い、確定・取消とモード遷移が退行しない。 [AT-13、AT-19](05-acceptance-test-gaps.md) |
| Vim 形式のキーマップ、leader、キーからアクション／別キーへの割当、割当解除、設定再読込、解決済み割当を反映する検索可能な Help | Preserve | 変更後の割当を確認できる。設定の編集・反映と無効値の通知を提供する。即時再読込の方式・対象項目は設計で決める。 [D-09](07-developer-decisions.md#d-09) [AT-20](05-acceptance-test-gaps.md) |
| 親・選択先・指定パス（現行 `:cd`）への移動、戻る・進む、リンクを辿った後の戻り、手動更新とオフライン時の再試行 | Preserve | ナビゲーションの結果を維持し、Dirty 保護・媒体の再照合を適用する。 [Epic 07](../epics/07-workspace-management.md) [Epic 08](../epics/08-storage-resilience.md) |
| ブックマーク、最近使ったルート | Preserve | よく使う場所を登録・選択して開ける。履歴の上限と新しい保存形式は設計する。 [Epic 07](../epics/07-workspace-management.md) |
| ドライブ・登録場所へのナビゲーション Dock、選択と一覧へのフォーカス復帰 | Redesign | 場所選択とキーボード操作を維持し、Adaptive UI で入口を再設計する。Windows Quick Access 統合は W07 不採用。 [Epic 07](../epics/07-workspace-management.md) [Epic 08](../epics/08-storage-resilience.md) |
| ディレクトリ展開・折りたたみ（一段・再帰・全体）、隠しファイル表示、自然順・ディレクトリ優先、名前・日時・サイズ・拡張子での並べ替え | Preserve | 日常の一覧操作と表示結果を維持する。旧設定名や初期値の互換は要求しない。 [現行設定](../../CONFIGURATION.md#display-and-sorting) |
| Fuzzy Finder で候補の場所へ移動・既定アプリで開く | Redesign | 一覧の Vim 検索、場所・ファイル Picker、Global Search を用途別に提供する。 [Epic 06](../epics/06-search-and-filtering.md) |
| ペイン分割、フォーカス移動、ペインを閉じる、複数の場所を並べた作業 | Redesign | 1 タブにつき最大 2 ペインとし、追加の場所はタブ・ウィンドウを利用する。旧 4 ペイン配置は新モデルに置換する。 [Epic 07](../epics/07-workspace-management.md) |
| 前回の場所・配置・ウィンドウ位置の復元、通常起動・明示パス起動 | Redesign | 復元を選べ、既定は 1 タブ・1 ペイン。スタートメニュー／パス指定起動の目的は継承し、明示要求を優先する。新しい状態保存に D-08 を適用する。 [Epic 04](../epics/04-explorer-replacement.md) [Epic 07](../epics/07-workspace-management.md) |
| インストーラーの任意の Explorer メニューからディレクトリを開く | Redesign | 明示設定から Windows 連携を利用し、利用できる入口・従来の補完経路は Epic 04 の実機結果で決める。 [Epic 04](../epics/04-explorer-replacement.md) |
| ウィンドウの終了、最小化、最大化・復元、移動・サイズ変更 | Preserve | 基本的な窓操作を行える。タイトルバーの描画・寸法やコマンド名は実装詳細。終了は D-01・D-04 に従う。 [Epic 04](../epics/04-explorer-replacement.md) |

## 実ファイル操作・付加機能

| 現行のワークフロー | 分類 | 再設計後の扱い |
| --- | --- | --- |
| OS クリップボードで実ファイルをコピー・切り取り・貼り付け、ファイルパスをコピー | Preserve | Explorer・外部アプリと相互に扱える。貼付けは管理経路で検証・承認して実行する。 [Epic 03](../epics/03-windows-shell-integration.md) [クリップボード](../../../crates/fyler-fsops/src/clipboard.rs) |
| 実ファイルの D&D（ペイン内外、Explorer と外部アプリ）、ペイン間のコピー・移動 | Preserve | 合意した操作効果と実結果を一致させる。新しいペイン構成と承認・履歴を使用する。仮想ファイル受信は W06 保留。 [AT-15](05-acceptance-test-gaps.md) [ドラッグ処理](../../../crates/fyler-app/src/drag_flow.rs) |
| 既定アプリで開く、外部端末を現在または選択ディレクトリで開く（現行 `:terminal`） | Preserve | 既定の関連付けを利用でき、適切な作業ディレクトリで端末を開ける。端末の選択・設定の詳細は設計する。 [端末起動](../../../crates/fyler-fsops/src/terminal.rs) [AT-18](05-acceptance-test-gaps.md) |
| Open With、従来の右クリックメニュー、管理者として対象ファイルを開く（現行 `:admin`） | Replace | Windows 標準 Open With、統合コンテキストメニュー、Windows 標準 UAC/Shell の起動経路に置換する。既知の変更は共通操作基盤へ接続する。 [Epic 03](../epics/03-windows-shell-integration.md) |
| 権限不足時に管理者権限で窓を開く案内 | Redesign | 権限不足と操作の選択肢を通知し、管理主体と個別操作の昇格を分離する。 [現行設定](../../CONFIGURATION.md#administrator-permission-prompt) [D-06](07-developer-decisions.md#d-06) |
| ZIP 展開（現行 `:extract`）、`.lnk` の作成（現行 `:shortcut`） | Redesign | ZIP 展開は Epic 09、ショートカット作成は Epic 03 の入口から共通ジョブ・承認へ接続する。複数形式の展開は F10 保留。 [Epic 03](../epics/03-windows-shell-integration.md) [Epic 09](../epics/09-file-management-utilities.md) |
| Git 状態・ブランチ、OneDrive プレースホルダーの識別、サイズ・更新日時 | Preserve | 現在の情報を安全に取得できる範囲で表示する。OneDrive の既存表示は維持し、S05 の状態管理は保留。情報列の拡充は V09 保留。 [Epic 03](../epics/03-windows-shell-integration.md) [Git 状態](../../../crates/fyler-fsops/src/gitstatus.rs) [OneDrive](../../../crates/fyler-fsops/src/onedrive.rs) |
| ディレクトリサイズの計算（現行 `gs`）、設定可能なステータスライン | Redesign | 必要時にサイズ・モード・パス等を確認できる。サイズ計算の非同期化と Windows 標準 UI の使い分け、表示項目の設定方式は設計する。 [Epic 03](../epics/03-windows-shell-integration.md) [Epic 08](../epics/08-storage-resilience.md) |
| テキストフォントのカスタマイズ、日本語フォールバック | Preserve | 文字の表示を変更でき、日本語を表示できる。 [AT-19、AT-20](05-acceptance-test-gaps.md) |
| Nerd Font によるファイル・フォルダの種類アイコン | Replace | Windows 標準の種類アイコンを使用する。組込みフォントや展開・状態の記号全体の廃止は未決。 [Epic 03](../epics/03-windows-shell-integration.md) |

## 廃止・配布の判断

| 現行の振る舞い | 分類・状態 | 理由・影響・代替 |
| --- | --- | --- |
| 通常・サイレントアンインストールの既定で設定・undo を削除 | Replace（D-08 で確定） | 復旧に必要な唯一のデータを失うおそれがある。設定・undo・復旧資産は既定保持に改め、データ削除は別の明示操作とする。 [現行インストーラー](../../../installer/fyler.iss) [D-08](07-developer-decisions.md#d-08) |
| 匿名フィードバックの入力・送信（現行 `:feedback`） | Retire 候補（未決） | 日常のファイル操作から独立している。GitHub Issues は不具合報告・要望の候補経路。廃止するとアプリ内の匿名送信が失われるため、廃止・代替・既存データの扱いは開発者が確定する。 [プライバシー](../../PRIVACY.md) [現行受付](../../../server/feedback-worker/README.md) |

棚卸しは用途をまとめた26行。継承13、再設計9、置換3、廃止確定0、廃止候補1。アンインストールの既定動作は D-08 による置換として扱う。配布経路（インストーラー・Scoop・ポータブル）には D-08 の保全を適用する。既存形式を引き継ぐ仕組みは D-09 の要求外。表で観測した機能以外に廃止判断が必要な機能が見つかった場合も開発者に戻す。採否は [SCOPE](../SCOPE.md)、横断試験は [受入条件](05-acceptance-test-gaps.md) を参照。
