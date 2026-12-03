# 第2ラウンドの Windows 実機手順

専用 Windows アカウントまたは VM を使う。両候補で同じ Windows build・GPU ドライバー・フォント・DPI/Hz・Neovim・入力・fixture を使用する。ログに版、SHA-256、媒体、IME、電源・AV、アプリと子プロセスの PID を残す。生成・列挙・アプリの paint・実 present を個別に記録する。[共通の測定条件](../../06-baseline-and-performance.md)・[GUI ビルドと自動試験](../../../../../poc/phase0/gui-round2-gpui/README.md)・[Host ビルドと自動試験](../../../../../poc/phase0/operation-host-rust/README.md)

| 項目 | 操作と合否 | 証拠 |
| --- | --- | --- |
| G-01/03 | Neovim タブで実キーから gg、F5、u、gg0、Ctrl+V、jj、Esc、Ctrl+E 2回、G。固定 fixture の行、選択範囲、F5 の接頭辞と undo 後の行、col/row・色・scroll を照合 | キー列と画面、input/flush/paint、対象 PID。自動 input とは別に採る |
| G-02/N-06 | MS-IME と CorvusSKK で Insert、Replace、cmdline の各場面を開く。未確定のまま異 DPI の窓へ移動、確定と取消を各々別試行。Esc、CorvusSKK のかな／ASCII を試す。元 Pane 以外の編集ゼロ、確定1回・取消0回 | IME とモード、候補位置の画面、DPI、対象 Pane/PID、前後の buffer |
| G-04/05 | 生成した実ファイルを Explorer と独立した別アプリの双方で送受。CTRL COPY、SHIFT MOVE、Esc、拒否を別 fixture で実施。貼付の完了通知と OLE の効果を採る。元・先の一覧とハッシュが一致し、失敗時に元を保持 | `dwEffect` とコピー先の実体、元の存在、取消理由。Windows backend が通知より先に COPY を返す経路では完了保証を別記 |
| G-06/N-07 | F5 で Dirty にして2窓へ移し、フォーカス・入力・異 DPI を確認。移動先で undo、復帰、再編集。ログの同一 Pane ID と Neovim PID、buffer と undo が維持される | `nvim_spawn`、`move_tab`、入力と画面を照合 |
| G-07/M-06/P-02 | 通常の2窓から標準ダイアログを開閉し、親 HWND と復帰先を比べる。Host の `shell-visible` から操作を出し、別プロセスの HWND、キャンセル、標準 UI の復帰を観測する。競合・呼出元消失は専用 fixture で個別に試行 | 親と呼出元の HWND/PID、標準 UI の動画、sink、HRESULT、aborted、前後の FS |
| G-08 | 幅880以上で Neovim／Files を切替。Files で1行選択し Preview に同じファイル名が出る。Display で Sidebar/Preview を切替、狭幅で折りたたみ、再拡大で同じ選択が戻る | 広狭とポップアップの画面、選択と表示フラグ、補助コード量 |
| G-09/10/11 | WPR の CPU/GPU と進捗の収録を開始し、同じ一覧・キー列・スクロールを実行。cache 状態を記録した冷5・温20。通常表示／非表示／最小化各60秒、窓1/2/5と窓サイズ別に計測 | ETL、PID 別の資源と生値、present と入力の時刻、中央値／p95／最大。アプリ callback と present を区別 |
| M-02/06/08 | 実 Shell が進行中または承認待ちの時点を記録し GUI を終了。GUI が消失しても未承認変更ゼロ。承認済みは結果または安全停止を照合。Job Object を使うランチャーでは GUI と Host の job 所属と寿命を別途確認 | GUI/Host/委譲先の PID・停止、Job Object の制限、進捗と journal。停止を確定できない間の排他を記録 |
| M-09/P-09 | 同一ログオン、別ログオン、別ユーザー、通常／昇格で状態照会と同時起動を行う。同一 fixture の SQLite と資産は旧所有者停止前に更新できないこと | 各実行の OS トークン区分、接続可否、ロック結果、要求 ID。ユーザー名の記録は試験用表記に置換 |

`shell-visible` を使う場合は端末1で生成し、Host を起動する。端末2では Host と同じ exe を指定し、標準 UI の所有窓が表示される実操作を確認する。この実行器では既存の宛先に対する暗黙の上書きを禁止する。試験中に同名の fixture を配置した場合は受付拒否・元／先保持が期待結果で、標準の衝突 UI 自体は追加検証になる。

```powershell
# 端末1。同じ $id を端末2に渡す
$id = [guid]::NewGuid().ToString('N')
& .\phase0-operation-host.exe init $id
& .\phase0-operation-host.exe host $id 0

# 端末2
$request = @{command='submit';id='aa';operation='copy';approved=$true;shell=@{owner=0;cancel=$false}}
& .\phase0-operation-host.exe shell-visible $id ($request | ConvertTo-Json -Compress)
& .\phase0-operation-host.exe client $id '{"command":"history"}'
& .\phase0-operation-host.exe client $id '{"command":"shutdown"}'
```

各候補と項目の結果・証拠・残余・代替を [第2ラウンドの検証表](README.md) に記録する。初回の生ログと証拠は [初回結果](../README.md) に保存。
