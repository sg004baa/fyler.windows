# Phase 0 実測と固定版の調査

## 実行環境

- Windows 11 Home build 26300、AMD Ryzen 7 5825U、x64。Neovim 0.12.6 の実行物 SHA-256 は `C319554FBC44733834DA80F2E9FD7CFB9331BB40DF48ECB10804C015E4DA62FD`。Node.js 24.22.3 の同梱 SQLite は 3.54.1。
- N は headless と実 buffer、M は Windows のローカル一時領域と実ファイルを使った。GPU、RAM 総量、DPI/Hz、電源・AV、OS キャッシュは当該ログで未測定。並行ビルドを含む環境の値で、製品の性能基準には使わない。現行 fyler の基準手順は [06](../06-baseline-and-performance.md)。
- 再実行のコマンドと fixture は [PoC の README](../../../../poc/phase0/README.md)。画面描画時間、CPU・GPU と配布実行は G/M の実機手順で追測する。[実機チェックリスト](windows-and-integration.md)

## G の固定版と差分

| 候補 | 固定値とライセンス |
| --- | --- |
| egui / eframe | 0.35.0、eframe の公開パッケージが示す Git SHA は `6f15dc0e16b26edce1fc2a05212eaf7e749c1d05`。MIT OR Apache-2.0。WGpu を有効化 |
| GPUI | Zed 公式公開パッケージ 0.2.2。その VCS 情報は `69e2130295c2649963eb639fc70b4f2ee8ea1624` と `dirty: true` を記録。配布アーカイブの SHA-256 は lockfile 内の `979b45cfa6ec723b6f42330915a1b3769b930d02b2d505f9697f8ca602bee707`。実験側では公式アーカイブを無改変で使い、同 SHA の Git tree と配布物の `src/` 全136ファイルを Git blob hash で照合し一致した。Apache-2.0 |
| 共通 | rmpv 1.3.1 は MIT、Windows bindings は MIT OR Apache-2.0。共通フォント Moralerspace Argon HW は既存の SIL OFL 1.1 を適用。配布前に候補ごとに対象プラットフォーム別の推移依存通知を確認する |

Arke の固定版では `gpui-pre` / `gpui-pre-windows` 0.3.11 へのローカルパッチがある。対応する比較用 Zed ソースの参照 SHA は `f816e1f9263e3a8ef63c4baaa02e1441ce1c6038`。PoC の依存とは版が異なる。以下は対象パッケージの静的調査で、導入効果は実機で判断する。[Arke のパッチ一覧](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/third_party/README.md)・[Arke の Cargo.toml](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/Cargo.toml)・[Arke のテキスト入力](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/ui/src/text_input.rs)・[GPUI 公開ソース](https://docs.rs/crate/gpui/0.2.2/source/)

| 分類 | 比較版での観測と対処 |
| --- | --- |
| アイドル VSync | Windows backend の `vsync.rs` に DwmFlush がある。同版で Arke の `frame_gate` 相当を確認できなかった。G-10 で常時の wake/present を実測する |
| テクスチャ | `directx_renderer.rs` のウィンドウ側で path intermediate/MSAA テクスチャを生成する。必要時だけ確保する Arke 差分の効果を測る |
| GPU 初期化 | `platform.rs` が DirectXDevices を生成する。Arke の別スレッド事前起動と機器別の効果を分ける |
| ポップアップ | 現 PoC は枠内表示を試す。枠外・親 HWND・非活性の本格ポップアップが必須になる場合は Win32 補完か Zed の新しい未改変版を再比較 |
| OLE | `CF_HDROP` 受信経路がある。PoC は共通 Win32 層で Shell 送出を呼び、受信通知と実転送を照合する。仮想ファイル W06 の Arke パッチは範囲外 |
| フォーカス・マウスキャプチャ | Arke の inactive click、capture loss、modal 再入の対策を比較版の実績へ外挿しない。G-02/05/06/07 で確認し、必要なら独立 Win32 層に限定して補う |
| IME | Arke の単一行編集の実装と Neovim grid は用途が異なる。PoC は各 framework の入力 API と共通 grid 境界を使う。DPI/候補表示と確定順序が条件 |

Windows API の参照。[Shell Clipboard Formats](https://learn.microsoft.com/en-us/windows/win32/shell/clipboard)・[SHDoDragDrop](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shdodragdrop)・[IFileOperationProgressSink](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ifileoperationprogresssink)

### ビルド結果

- Windows MSVC の初回 build は `rust-lld` が `kernel32.lib`、`ntdll.lib`、`ws2_32.lib` などを開けず停止。Windows SDK を含む x64 開発者環境で再試験する。
- Windows GNU は Strawberry Perl 同梱 GCC 13.2.0 を確認。日本語パスの target は GNU ld の出力先でエラーになった。ASCII のローカル一時領域で両候補の check と、実 Neovim RPC を含む共通テスト2件に成功。初回の link は日本語パスにあった GNU import library `windows.0.52.0` を解決できなかった。MinGW の import library を ASCII 一時領域に置き、LIBRARY_PATH を設定して両候補の link に成功した。[egui 実行](gui-egui-windows-gnu.txt)・[GPUI 実行](gui-gpui-windows-gnu.txt)。[型検査とテストの抜粋](windows-gnu-check.txt)
- WSL 2 Ubuntu に MinGW があった。一時領域へ Rust 1.100.0 と GNU target を用意し、両候補の GNU check と link に成功した。egui は Windows で入力7件、flush と paint、正常終了まで到達。一方、GPUI の当初の exe は Resource Directory が空で、TaskDialogIndirect を解決できず 0xc0000139 を返した。PoC 側で Common Controls 6 のマニフェストを埋めると初期化に進んだが、公開 GPUI のデバッグシェーダーはビルド時の Linux CARGO_MANIFEST_DIR を Windows 側で参照し、DirectWrite が OS error 3 で失敗した。上流ソースを変更せず、Windows ネイティブビルドを代替とする。cargo-xwin、clang-cl、lld-link、SDK を使った MSVC link は機材を用意して別途実施する。[egui 実行](gui-egui-wsl-gnu-final.txt)・[GPUI 初期失敗](gui-gpui-wsl-gnu.txt)・[GPUI マニフェスト後](gui-gpui-wsl-launch-diagnostic.txt)・[Common Controls マニフェストの仕様](https://learn.microsoft.com/en-us/windows/win32/sbscs/enabling-updated-common-controls-visual-styles-and-themes)[具体的な手順](../../../../poc/phase0/README.md#gui-ビルドと比較)

### 100,000 件の一覧

同じ生成データを Windows GNU の両候補で開いた。fixture 生成時間は別ファイルに記録した。egui の列挙は 85.5 ms、初回一覧 callback は列挙開始を含めアプリ起動から 457.0 ms、可視範囲は 0–21 の22行。GPUI は 109.4 ms、初回の高さ測定を除く一覧 callback は 692.3 ms、0–20 の21行。描画へ渡した行範囲の証拠であり、入力から present までの時間は実機追試。反復やキャッシュ条件を揃えた性能選定は保留。[生成](list-fixture-windows.json)・[egui](list-egui-windows-gnu.txt)・[GPUI](list-gpui-windows-gnu.txt)

## N の観測

- 同じ `gg0d` → フォーカス移動 → `w` を試すと、共有タブの直接切替では B の先頭が空になった。ペイン単位は B を保持し A の operator 待ちが残った。共有案で operator 中の切替を保留した小試験では B の内容を保持した。leader 待ち、遅延入力や IME に一般化するには追加検証が必要。レジスタ 0 とマクロ a の共有／分離も観測した。[実 RPC のログ](neovim-windows-smoke.jsonl)
- 1、10、30、50 タブを x64 Windows で展開。全分割50タブは 50 対100プロセス、合計 private bytes は 239.8 MB 対475.6 MB。子ごとの初編集時間の中央値／p95／最大はタブ 150.57／199.62／214.02 ms、ペイン 155.96／178.06／183.90 ms。小規模 3 タブ全分割のアイドル private bytes は約 14.4 MB 対 28.5 MB。短い観測区間の CPU 差 0 は分解能内の観測。大規模の起動時刻とプロセスの全生値も保存した。[小規模の資源](neovim-resources-smoke.csv)・[台数別の生値](neovim-windows-scale.jsonl)・[全規模の資源](neovim-resources-scale.csv)
- Neovim 起動と復帰のコストを判断する際は、履歴を持つ Clean も保持対象。履歴なしの限定 fixture は終了後に buffer、view、Normal モード・レジスタを復元した。Dirty 状態は保持したまま評価した。750 ms 待たせたエンジンに RPC を送る間、別エンジンから実 buffer を取得した。保存待ちの対象 buffer の changedtick は維持し、独立ペインを編集した。[RPC ログ](neovim-windows-smoke.jsonl)・[射影の実 Vim 試験](projection-windows.jsonl)
- 次の比較にはペイン単位を安全側の対照にする。タブ単位の資源差を評価しつつ、入力所有権を実際のターゲットと同期できる方式を再試験する。レジスタ共有仕様は開発者レビューに残す。

## M の観測

- A は同一 OS プロセスの Worker、C は別 Node プロセス。C の IPC は継承チャネルとハーネス中継を使う。要求前の切断と受付後の応答喪失、再接続、同 ID の再照会、一回の実変更を実ファイル＋SQLite で照合した。
- A の GUI 死は管理主体も停止し受付の journal が残った。C では同じ点で GUI のみを停止し、Host を保持し別 GUI から進捗状態を照会して完了した。管理主体を公開直後に終了した両案は `started`、元・宛先・退避を残し、第二主体を拒否。承認時の元と退避・宛先の実体 ID を照合し、両方式で部分成功と観測した。破損 journal の試行では原本を変更せず開始を拒否した。[実行ログ](operation-windows.jsonl)
- 発行した copy 5回ずつの中央値／p95・最大（ms、nearest rank）は、A ready 165.28／226.48、C ready 107.89／112.63、A copy 往復 40.91／45.41、C 42.85／45.17、A 状態照会 0.79／1.30、C 0.86／1.02。ready 時の working set 中央値は A 約62.2 MB、C は Host 約44.9 MB と GUI 約44.4 MB。CPU 時間は ready 時点のプロセス累積値を記録した。Node 起動と中継を含む計測で、製品構成での勝敗は保留。
- A の利点は接続・同期の実装量。C の利点は GUI クラッシュの隔離。名前付きパイプの独立プローブで同一ログオンの接続と OS トークン照合に成功した。[証跡](pipe-windows.txt) C の採否には GUI Job Object、Windows の OS トークン認証、再接続履歴・進捗の一貫性、署名・配布構成が条件。管理主体の有無と Shell／Preview 隔離は独立に評価する。
- Arke 固定版の主プロセスに操作キュー、メモリの履歴と操作センターがある。Shell Host は `--shell-host` で隔離。fyler の耐久受付・復旧・セッション間の資産引き継ぎは別に試験する。[op_queue.rs](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/op_queue.rs)・[explorer/ops.rs](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/explorer/ops.rs)・[op_center.rs](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/op_center.rs)・[shell_host.rs](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/shell_host.rs)・[lib.rs](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/lib.rs)・[update_quiet.rs](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/update_quiet.rs)
