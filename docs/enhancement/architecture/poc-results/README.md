# Issue #103 比較 PoC の検証表

この表は試験時点の記録。[最終決定](../07-architecture-decisions.md)・[残る試験の実施先](../05-poc-plan.md)。

[独立 PoC の実行手順](../../../../poc/phase0/README.md)・[優先 PoC](../05-poc-plan.md)・[開発者判断](../07-architecture-decisions.md)・[実機と統合の手順](windows-and-integration.md)・[実測と上流調査](observations.md)

Pass は記載の fixture・版・合否条件で観測した結果。Pending は一部実装、一部観測または未実行。Blocked は環境・依存条件で停止。Fail は観測した契約違反。N/A は方式の適用範囲外。未確定の性能閾値は設定しない。開発者の技術選定は保留。

## G — AD-01=B

実行条件は [G の実機手順](windows-and-integration.md#g-実機手順)。G-05 は実体と返却効果が揃った場合だけ合格。

| ID | 試験・合否 | egui | 上流 GPUI | 証拠・残余／代替 |
| --- | --- | --- | --- | --- |
| G-01 | 同じ入力列で flush 後の grid、カーソル、色、scroll が一致 | Pending | Pending | [共通 linegrid と実 Neovim RPC](windows-gnu-check.txt)。[egui paint](gui-egui-windows-gnu.txt) と [GPUI paint](gui-gpui-windows-gnu.txt) を取得。色と実 present の照合を残す |
| G-02 | MS-IME の未確定、候補位置、確定各1回、取消0回、Insert/Replace/cmdline | Pending | Pending | 各 GUI の IME アダプター。DPI と OS フォーカスを実機確認 |
| G-03 | Vim 移動、F5、undo、Visual Block が期待のバッファへ届く | Pending | Pending | 自動入力7件は両方到達。手動キーへの割当と mode 遷移は別途確認 |
| G-04 | Explorer と双方向で CF_HDROP、希望／実行効果と実体を照合 | Pending | Pending | 同じ HWND ベースの clipboard 部分実装。受信 MOVE の完了通知は追加が必要 |
| G-05 | Explorer と別アプリで実ファイルの双方向 COPY/MOVE、取消・拒否が正しい | Pending | Pending | Shell OLE 送出と fixture 内の COPY。受信側の効果確定／MOVE を追試 |
| G-06 | 2 HWND、異 DPI、フォーカス、タブ移動で同一エンジンと入力所有を保持 | Pending | Pending | 二窓で Editor を保持したタブ移動を試す。異 DPI と Dirty の移送は [N-07](#n--ad-02e) と合流 |
| G-07 | 呼出元 HWND の STA、標準 UI、取消とフォーカス復帰 | Pending | Pending | 共通 Windows ダイアログ。各 HWND と焦点の実機確認 |
| G-08 | タブ・サイドバー・ポップアップ・表示切替、戻り先と狭い幅 | Pending | Pending | Neovim／Files の切替と表示メニュー。狭い幅、サイドバー、枠外 popup は追試 |
| G-09 | 100,000 件を同じ行高で可視範囲のみ描画。列挙・入力・描画を分離 | Pending | Pending | 共通実ファイル100,000件で [egui 22行](list-egui-windows-gnu.txt)・[GPUI 21行](list-gpui-windows-gnu.txt) を描画に渡した。スクロール入力から present は追試 |
| G-10 | idle・非表示・最小化を各60秒測る | Pending | Pending | CPU・GPU・private bytes・描画回数を記録。GPUI の Windows VSync は重点 |
| G-11 | 冷5・温20、初回表示と操作可能フレームを分ける | Pending | Pending | `grid_painted` はアプリの paint 観測点。実 present は ETW で照合 |
| G-12 | WSL GNU、WSL MSVC link、Windows 実行、配布起動 | Pending | Blocked | 両候補の WSL GNU check/link 成功。WSL 版 egui は Windows 起動。上流 GPUI の HLSL ビルドパスで起動停止。MSVC の結果は [未検証](observations.md#ビルド結果) |
| G-13 | 版、差分、ライセンス、補助コードと更新再試験の工数を比較 | Pending | Pending | [上流調査](observations.md)。OLE/IME と配布の未実装工数を含める |

## N — AD-02=E

[入力とライフサイクルのログ](neovim-windows-smoke.jsonl)・[台数別ログ](neovim-windows-scale.jsonl)。運用条件と手動試験は [N の実機手順](windows-and-integration.md#n-実機手順)。

| ID | 試験・合否 | タブ | ペイン | 証拠・残余／代替 |
| --- | --- | --- | --- | --- |
| N-01 | spawn、API 往復、最初の実 buffer 編集を個別に測る | Pass | Pass | `startup` と `scale.engines`。GUI の操作開始時間は G-11 |
| N-02 | 1/10/30/50 tab × 分割率、プロセス数・CPU・メモリ | Pending | Pending | `scale`。台数・起動時間・CPU/private/working/handles の [全規模サンプル](neovim-resources-scale.csv)。各点1回のため性能判定は保留 |
| N-03 | RPC/通知が遅いときも切替先以外を編集しない | Fail | Pending | `operator_switch`。タブの直接切替で B の先頭行を削った。完了境界を設けた方策を再試験 |
| N-04 | Undo、Visual Block、cmdline、operator/keymap 待ちを対象別に照合 | Pending | Pending | `contracts` と `operator_switch`。未完モードの保持・取消 UX と通常 Visual を追試 |
| N-05 | ヤンク、貼付、レジスタ、マクロを別ペインから観測 | Pending | Pending | register 0 と macro a はタブで共有、ペインで独立。貼付 UX は開発者レビュー |
| N-06 | IME 中の切替後、元ペインへの確定1回または取消0回 | Pending | Pending | G-02/G-06 と連携。headless では OS 変換を試せない |
| N-07 | Dirty の窓間移動で PID、内容、Undo と対象を保持 | Pending | Pending | G-06/P-06。表示移動時の実機試験が残る |
| N-08 | 強制死とハングで他タブを止めず、復旧可能範囲が分かる | Pending | Pending | 強制死の `sibling_survived` はタブ false・ペイン true。待たせた RPC と独立エンジンを `stalled_rpc` で記録。強制死後の Dirty 復旧は残る |
| N-09 | 遅延起動、Clean の checkpoint→終了→復帰、Dirty・IME 保持 | Pending | Pending | `lifecycle`。履歴なし Clean は再生成し、履歴付きは保持理由を記録。両ペイン・タイミング・未確定 IME を追試 |
| N-10 | 保存対象だけ制限し、別ペインに入力・保存が漏れない | Pending | Pending | `save_gate` で対象版を維持し独立ペインを編集。D-01 の実 FS 保存との結合は残る |
| N-11 | RPC 完了、モード、復元と障害処理のコード・追従工数 | Pending | Pending | Lua 比較ソース。タブの安全なルーティングと余分な状態復元を試算 |

## M — AD-03=D

[Windows の実ファイル・journal ログ](operation-windows.jsonl)。A はワーカー、C は別 OS プロセス。C の接続はハーネスが中継する継承 IPC。実装する名前付きパイプのアクセス制御と OS トークン判定は M-09 で別途検証する。

| ID | 試験・合否 | A | C | 証拠・残余／代替 |
| --- | --- | --- | --- | --- |
| M-01 | 同じ実ファイル copy/move、承認なしと関連 Dirty の拒否、個別結果を照合 | Pass | Pass | `copy/move/replaced`。単一新規宛先・ローカル fixture の結果 |
| M-02 | GUI のプロセス死が管理主体と既承認ジョブにどう波及するか | Pass | Pass | `guiLoss`。A は受付状態が残る。C は別 GUI 再接続後に継続。未承認・モーダル待ちは M-06 |
| M-03 | 管理主体死の前後で journal、元、宛先、退避を照合／復旧 | Pending | Pending | `hostLoss`。publish 後、元未削除、started、退避残存、第二主体拒否。復旧の明示手続きは残る |
| M-04 | 受付前後の切断、ACK 消失、ID 照会、複数適用ゼロ | N/A | Pending | A は内部キューで結果を照会。C は `beforeReceipt/lostReply` の状態照会と重複拒否。OS pipe 境界の注入を残す |
| M-05 | GUI 再接続で進捗・結果・履歴に欠落なし | N/A | Pending | C は再接続時の status/history を照合。購読中断と進捗の再同期を残す |
| M-06 | HWND/STA モーダル、消失時の承認待ちと焦点 | Pending | Pending | G-07 と P-02。操作実行器の標準 UI を接続する |
| M-07 | 取消・実停止確認・結果記録後に正常終了 | Pass | Pass | `cancel`。pause 中の終了拒否、結果記録とテスト端点終了。Shell 委譲に対しては P-02/P-05 |
| M-08 | 警告付き強制終了、停止不明の排他と資産保全 | Pending | Pending | `hostLoss`。marker と退避を保持。警告と委譲先実停止を未検証 |
| M-09 | 同時起動と旧主体未確認時の拒否、OS トークンと所有権 | Pending | Pending | 生存・死亡後の fixture marker と [同一ログオンの OS トークン](pipe-windows.txt) を別々に検査。別ログオンと管理主体への接続は P-09 |
| M-10 | 冷温開始、通信遅延、CPU・メモリ比較 | Pending | Pending | copy 反復、status 往復、ready 時点の CPU 時間と working set。Node 起動／ブローカーを含む観測 |
| M-11 | 障害注入、復旧と同期に要るコード・寿命コスト | Pending | Pending | 共通 manager と A/C 端点。OS での所有権・寿命管理が残る |
| M-12 | 同一 exe の内部モード／別バイナリ、配布と初期化 | Pending | Pending | Node の内部モードで headless。Windows バイナリ化とパッケージ比較が残る |

## 横断追跡

既存の [P 詳細](../../review/04-poc-candidates.md)・[AT 詳細](../../review/05-acceptance-test-gaps.md) の合格条件を維持する。表は比較から証拠を追うための入口。

| 論点 | 既存 PoC | 横断受入 | 試験入口 |
| --- | --- | --- | --- |
| A-01 対象・変更 | P-02/03/05/08 | AT-02/06/10/11 | M-01/06、媒体と個別結果 |
| A-02 停止・競合 | P-02/03/05/08 | AT-02/04/09/10/11 | M-03/07/08、USB・SMB |
| A-03 射影 | P-06 | AT-01/05/17/20 | G-01/03、N-03/04/10 |
| A-04 入力と分割 | P-06 | AT-13/17/19/20 | G-02/03/06/08、N-03〜07/09 |
| A-05 負荷と媒体 | P-02/04/05/07 | AT-04/09/12/16 | G-09〜11、N-02、M-07/10 |
| A-06 復旧・履歴 | P-08/09/10 | AT-01/03/08/11/14/21/22 | M-03/04/07〜09、N-08/09/10 |
| A-07 Windows | P-01/02/03/04/06 | AT-06/07/10/12/13/15/19 | G-04〜08、M-06 |
| A-08 所有・起動 | P-01/09/10 | AT-07/08/14/21 | M-02/04/05/09/12 |
| A-09 読取り・権限 | P-04/07 | AT-09/12/16/18 | G-09、GUI 側の世代／ACL と指数失効 |
| A-10 資源 | P-07、基準計測 | AT-16 | G-09〜13、N-01/02/09/11、M-10/11/12 |

P-06/02/05/10/09 の [関連試験](windows-and-integration.md#関連-p-の試験) を用意する。P-01/03/04/07/08 は既存計画の機能別 PoC で判定する。
