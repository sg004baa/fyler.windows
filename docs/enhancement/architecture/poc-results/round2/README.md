# Issue #103 第2ラウンド

この表は試験時点の記録。[最終決定](../../07-architecture-decisions.md)・[残る試験の実施先](../../05-poc-plan.md)。

初回の比較表・コード・生ログは [初回結果](../README.md) とコミット 1068313 に記録。第2ラウンドの判断は [開発者レビュー](../../07-architecture-decisions.md) に従う。初回の限定 Pass は当時の fixture と条件に適用する。

[実行結果と環境・ハッシュ](observations.md)・[実機手順](windows.md)・[生ログ](evidence/)

## G — GUI の採用は保留

| ID | egui 0.35.0 | 更新版 GPUI | 追加判定の条件と引継ぎ |
| --- | --- | --- | --- |
| G-01 | Pending | Pending | 両 MSVC release の flush・paint と共通 RPC テスト2件を確認。色と scroll の実画面照合を残す |
| G-02 | Pending | Pending | MS-IME と CorvusSKK の確定・取消・Esc、SKK のかな/ASCII、Insert/Replace/cmdline、異 DPI。各入力の Pane を照合 |
| G-03 | Pending | Pending | 自動入力7件の実 RPC と共通テストを確認。実キーで F5・Visual Block・編集 Undo と buffer を照合する |
| G-04 | Pending | Pending | Explorer と実 CF_HDROP の送受、copy/cut/paste、返却効果と実 FS |
| G-05 | Pending | Pending | 標準 backend の受信は COPY の静的観測。Explorer と別アプリの双方向・取消・拒否、転送と効果を照合。未成立の MOVE は独立 Win32 層で検証 |
| G-06 | Pending | Pending | 2 HWND と異 DPI、Dirty Tab 移動前後の同一 Pane ID・Neovim PID・buffer・Undo。N-06/07 と共用 |
| G-07 | Pending | Pending | HWND/STA、標準 UI、取消後の焦点復帰と結果。M-06/P-02 と共用 |
| G-08 | Pending | Pending | 両 PoC にタブ、サイドバー、プレビュー、枠内メニューと狭幅切替を用意。実機で選択・状態保持とフォーカスを確認 |
| G-09 | Pending | Pending | 10万件を同じ fixture で各20回。列挙と可視行 callback を分離。スクロール入力、ETW present と実表示は残る |
| G-10 | Pending | Pending | 表示・非表示・最小化各60秒の1窓サンプルを取得。2/5窓・異サイズ、wake、VSync、present、GPU は残る |
| G-11 | Pending | Pending | 20回の初回 grid paint を取得。冷5回、最初の実 present と操作可能時点は残る |
| G-12 | Pass | Pass | WSL MSVC release link と、Windows 上の起動・描画・正常終了を確認。GPUI の fxc 生成と WSL オフラインの再ビルドを確認 |
| G-13 | Pending | Pending | 上流差分とライセンス、推移依存通知、独立 Win32 補完、更新追従を評価 |

G-12 を両候補が通過したため必須機能の実機試験を継続する。性能の予備値には GPUI の private bytes が少ない観測がある。入力・転送・Windows 統合を通過した候補について、実 present、複数窓、保守費も測って移行効果を判断する。明確な効果がなければ egui を推奨する。操作エンジン全体・永続 Undo・全媒体の復旧は統合試験へ引き継ぐ。

## N — ペイン単位を正式採用

タブ共有の比較は終了。下表の状態は採用済み方式に関する第2ラウンドの判定。初回の結果は [N の比較表](../README.md#n--ad-02e) に記録。

| ID | 状態 | 引継ぎ先と受入条件 |
| --- | --- | --- |
| N-01 | Pending | 製品相当の大規模 buffer、GUI 接続、最初に操作可能になるまでを採取 |
| N-02 | Pending | 製品相当の遅延起動・並列数・資源を計測して予算を判断 |
| N-03 | Pending | ペイン別の非同期入力制御。遅延中も誤編集・誤保存ゼロ |
| N-04 | Pending | 採用方式の Undo・Visual Block・operator・cmdline の受入試験 |
| N-05 | Pending | レジスタとマクロがペイン間で独立する仕様を確認 |
| N-06 | Pending | G-02/G-06 と統合。変換中に移動し、元ペインへの確定1回または取消 |
| N-07 | Pending | G-06/P-06。Dirty 移動後も同一 Pane/PID・内容・Undo を保持 |
| N-08 | Pending | ハング・強制終了時に GUI と他ペインの応答を維持し、Dirty 復旧範囲を確定 |
| N-09 | Pending | 遅延起動と負荷抑制を先行。休止採用時は Clean の編集履歴と Dirty・IME の保全を検証 |
| N-10 | Pending | 操作管理との統合。保存対象だけを制限し、別ペインと部分成功・取消・復旧を照合 |
| N-11 | Pending | ペイン所有・同期・寿命・復旧コードの保守性を詳細設計で確認 |

## M — Rust Operation Host の採用は保留

| ID | C の状態 | 追加判定の条件と引継ぎ |
| --- | --- | --- |
| M-01 | Pending | 生成 fixture の承認拒否と実 copy/move・個別結果を確認。D-01/02/05 の編集状態・世代連携が残る |
| M-02 | Pending | 書込み中にクライアントの Job を閉じ、独立 Host で完了。Host を同じ Job に所属させた対照では停止。本物の GUI と Shell 承認待ちを含めて追試 |
| M-03 | Pending | Host 再起動時の SQLite、元、宛先、一時ファイルの照合と破損 journal 拒否を確認。公開直後・Shell 委譲先と実退避の照合を残す |
| M-04 | Pending | 不完全フレームと実行中の ACK 消失、再送時の履歴・別計画拒否を確認。受付 commit 前後の追加故障点を残す |
| M-05 | Pending | 新クライアントから実行中・確定・履歴を直接照会。進捗通知の欠落・再購読は残る |
| M-06 | Pending | 別プロセス HWND、STA、実 IFileOperation copy/move、sink 取消・HRESULT と実体を照合。標準衝突 UI、フォーカス、HWND 失効を残す |
| M-07 | Pass（fixture） | copy/move・取消・復旧結果を記録し、明示通常終了で Host が終了。長時間 Shell の実停止確認は M-08 |
| M-08 | Pending | Host 死後に未解決・一時資産を保全し新規変更を拒否。警告 UI、外部委譲先の実停止と本格退避は残る |
| M-09 | Pending | 同一ログオン双方の OS トークン照合、匿名拒否、同 fixture の第二ライター拒否を確認。別ログオン・ユーザー・昇格、製品の単一主体を残す |
| M-10 | Pending | A/C の20状態照会、C の ready・CPU・private/working/handles を取得。冷温起動・負荷と実停止から記録までの分布は残る |
| M-11 | Pending | 認証・進捗同期・再接続・所有権・寿命管理のコードと運用負担を比較 |
| M-12 | Pending | GUI/GPU 初期化を行わない headless 内部モードを検証。別バイナリとの差は引き継ぐ |

A は同一プロセス内通信の性能対照に使用。M-04/05 の直接 IPC 固有条件は A では N/A。C 固有の必須条件に実際の不成立があれば A を再検討する。共通の実行器・永続復旧の課題は両方式に適用する。

| C の採用前判定 | 状態 | 追跡 |
| --- | --- | --- |
| 1 GUI クラッシュ後の独立生存 | Pass（異常終了の fixture） | M-02 |
| 2 GUI 再起動後の認証済み直接接続 | Pass（同一ログオンの fixture） | M-05/09 |
| 3 耐久受付済み操作の重複防止 | Pass（ACK 消失後の再送） | M-03/04 |
| 4 同一セッションの単一主体 | Pending | M-09 |
| 5 旧主体の停止と所有権の安全な判定 | Pending | M-03/08/09 |
| 6 Shell UI の所有・承認・取消 | Pending | M-06 |
| 7 GUI 不在時の未承認変更ゼロ | Pending | M-01/02/06 |
| 8 停止未確認時の排他・保全 | Pending | M-03/08 |
| 9 通常終了後に意図しない常駐なし | Pass（fixture） | M-07/12 |
| 10 起動・資源・実装コストに重大な問題なし | Pending | M-10/11/12 |

## 実機と統合

[初回の実機手順](../windows-and-integration.md) と [P/AT 対応](../README.md#横断追跡) を使う。G-02/06 は MS-IME と CorvusSKK を各々試し、変換中にモニター間移動・Pane 切替・Dirty Tab 移動を行う。G-04/05 は各方向で COPY/MOVE、取消、拒否を別々の fixture で試す。ログに実行物ハッシュ、IME/モード/DPI、OS が受け取った効果、転送前後の実体、担当 Pane/PID を残す。G-07/M-06 と P-02 はポンプ・親 HWND・取消を共用し、P-05 の停止未確認、P-09 の所有権、P-10 の耐久記録・復旧を同じ要求 ID で追跡する。

AD-01/03 の開発者レビュー後、選定された GUI と AD-02 のペイン方式、選定された操作管理で実施。二窓・異 DPI の Dirty タブを移動し、保存対象だけを制限した状態で別ペインを編集する。承認済み Shell 操作の途中で GUI を終了し、再起動後に記録・実体・未適用編集を照合する。取消と部分成功を試し、停止未確認の排他、復帰したフォーカス、実変更順の Undo、復旧資産を確認する。選定に関係しない横断シナリオは [優先 PoC](../../05-poc-plan.md) と [横断受入](../../../review/05-acceptance-test-gaps.md) に引き継ぐ。
