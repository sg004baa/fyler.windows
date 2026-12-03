# Issue #103 第2ラウンド

初回の比較表・コード・生ログは [初回結果](../README.md) とコミット 1068313 に記録。第2ラウンドの判断は [開発者レビュー](../../07-architecture-decisions.md) に従う。初回の限定 Pass は当時の fixture と条件に適用する。

## G — GUI の採用は保留

| ID | egui 0.35.0 | 更新版 GPUI | 追加判定の条件と引継ぎ |
| --- | --- | --- | --- |
| G-01 | Pending | Pending | 同じ grid の flush、色、カーソル、scroll を実画面と照合 |
| G-02 | Pending | Pending | MS-IME と CorvusSKK の確定・取消・Esc、SKK のかな/ASCII、Insert/Replace/cmdline、異 DPI。各入力の Pane を照合 |
| G-03 | Pending | Pending | 実キーで F5、Visual Block、編集 Undo を行い buffer の内容・世代を照合 |
| G-04 | Pending | Pending | Explorer と実 CF_HDROP の送受、copy/cut/paste、返却効果と実 FS |
| G-05 | Pending | Pending | Explorer と別アプリで双方向 OLE、COPY/MOVE、取消と拒否。元・先と返却効果を照合し、共通 Win32 層と backend 制約を切り分ける |
| G-06 | Pending | Pending | 2 HWND と異 DPI、Dirty Tab 移動前後の同一 Pane ID・Neovim PID・buffer・Undo。N-06/07 と共用 |
| G-07 | Pending | Pending | HWND/STA、標準 UI、取消後の焦点復帰と結果。M-06/P-02 と共用 |
| G-08 | Pending | Pending | 同じタブ、サイドバー、プレビュー、ポップアップと狭幅切替。コード量と状態管理を比較 |
| G-09 | Pending | Pending | 10万件、同一表示条件で列挙・レイアウト・paint・ETW present・入力から実表示を分離 |
| G-10 | Pending | Pending | 表示・非表示・最小化各60秒。1/2/5窓と異サイズの CPU、wake、VSync、present、private/working set、GPU |
| G-11 | Pending | Pending | 冷5・温20、初回表示と初回操作可能までの中央値、p95、最大 |
| G-12 | Pending | Pending | WSL で MSVC release link、Windows で起動・描画・終了。上流シェーダー生成とハッシュを記録 |
| G-13 | Pending | Pending | 上流差分とライセンス、推移依存通知、独立 Win32 補完、更新追従を評価 |

まず G-12 の成立性を判定する。技術上の不成立が再現した候補はそこで終了し、環境起因の Blocked は再試験条件を添えて開発者へ返す。両候補が必須項目を満たしたら、GPUI の移行効果を評価する。明確な効果がなければ egui を推奨する。操作エンジン全体・永続 Undo・全媒体の復旧は統合段階の試験へ引き継ぐ。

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
| M-01 | Pending | 共通計画・承認、実ファイル copy/move と個別結果。D-01/02/05 の編集状態・世代連携 |
| M-02 | Pending | GUI が実変更中に異常終了しても Host は独立。Job Object と GUI 不在の承認境界を照合 |
| M-03 | Pending | Host 再起動時に SQLite・実 FS・退避を照合。破損 journal と未解決資産の保全 |
| M-04 | Pending | 直接 IPC で受付前・中・後に切断し、ACK 消失後に同じ ID を照会・再送。二重適用ゼロ |
| M-05 | Pending | 再起動クライアントが直接接続し、進捗・状態・結果・履歴の欠落を検出・回復 |
| M-06 | Pending | IFileOperation、STA ポンプ、進捗 sink、aborted と HRESULT。別プロセス HWND、衝突・取消・焦点・HWND 失効を実機照合 |
| M-07 | Pending | 実停止と結果記録後に通常終了し、全試験プロセスの終了を確認 |
| M-08 | Pending | 停止未確認中は排他。警告付き明示強制終了後に未解決資産を保全 |
| M-09 | Pending | 同時起動、同一ログオン・別ログオン・別ユーザー・通常/昇格で DACL と両端トークン、永続資産の単一ライターを照合 |
| M-10 | Pending | 冷5・温20、ready/初回要求/通信/実変更/実停止と記録。CPU/private/working/handles |
| M-11 | Pending | 認証・進捗同期・再接続・所有権・寿命管理のコードと運用負担を比較 |
| M-12 | Pending | headless 内部モードと別バイナリのサイズ、起動、依存・配布を比較 |

A は同一プロセス内通信の性能対照に使用。M-04/05 の直接 IPC 固有条件は A では N/A。C 固有の必須条件に実際の不成立があれば A を再検討する。共通の実行器・永続復旧の課題は両方式に適用する。

| C の採用前判定 | 状態 | 追跡 |
| --- | --- | --- |
| 1 GUI クラッシュ後の独立生存 | Pending | M-02 |
| 2 GUI 再起動後の認証済み直接接続 | Pending | M-05/09 |
| 3 耐久受付済み操作の重複防止 | Pending | M-03/04 |
| 4 同一セッションの単一主体 | Pending | M-09 |
| 5 旧主体の停止と所有権の安全な判定 | Pending | M-03/08/09 |
| 6 Shell UI の所有・承認・取消 | Pending | M-06 |
| 7 GUI 不在時の未承認変更ゼロ | Pending | M-01/02/06 |
| 8 停止未確認時の排他・保全 | Pending | M-03/08 |
| 9 通常終了後に意図しない常駐なし | Pending | M-07/12 |
| 10 起動・資源・実装コストに重大な問題なし | Pending | M-10/11/12 |

## 実機と統合

[初回の実機手順](../windows-and-integration.md) と [P/AT 対応](../README.md#横断追跡) を使う。G-02/06 は MS-IME と CorvusSKK を各々試し、変換中にモニター間移動・Pane 切替・Dirty Tab 移動を行う。G-04/05 は各方向で COPY/MOVE、取消、拒否を別々の fixture で試す。ログに実行物ハッシュ、IME/モード/DPI、OS が受け取った効果、転送前後の実体、担当 Pane/PID を残す。G-07/M-06 と P-02 はポンプ・親 HWND・取消を共用し、P-05 の停止未確認、P-09 の所有権、P-10 の耐久記録・復旧を同じ要求 ID で追跡する。

AD-01/03 の開発者レビュー後、選定された GUI と AD-02 のペイン方式、選定された操作管理で実施。二窓・異 DPI の Dirty タブを移動し、保存対象だけを制限した状態で別ペインを編集する。承認済み Shell 操作の途中で GUI を終了し、再起動後に記録・実体・未適用編集を照合する。取消と部分成功を試し、停止未確認の排他、復帰したフォーカス、実変更順の Undo、復旧資産を確認する。選定に関係しない横断シナリオは [優先 PoC](../../05-poc-plan.md) と [横断受入](../../../review/05-acceptance-test-gaps.md) に引き継ぐ。
