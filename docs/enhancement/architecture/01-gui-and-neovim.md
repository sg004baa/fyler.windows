# GUI・Neovim・編集射影

Explorer を実ファイルの受け渡し、標準ダイアログ、IME の位置・フォーカスの対照にする。Vim の範囲編集は同一の Neovim 入力列を両 GUI に流して比較する。現行の [入力](../../../crates/fyler-gui/src/input.rs)・[RPC](../../../crates/fyler-engine-nvim/src/engine.rs) を起点にする。

| 判断軸 | egui / eframe 0.35 を継続 | 上流 GPUI で表示層を再実装 |
| --- | --- | --- |
| redraw・入力 | 既存の変換と描画を使える。viewport ごとの入力所有を追加 | Window と要素に入力を割り当て、grid・RPC アダプターを新設。Arke の一覧操作だけでは Vim 編集の証拠にならない |
| 日本語 IME | IME イベントとカーソル矩形を変換。Insert・Replace・コマンドラインの DPI 跨ぎを再検証 | テキスト入力インターフェースに編集範囲と bounds を返す。候補の HWND・座標・確定順を実機確認 |
| 実ファイル・標準 UI | viewport の HWND と OLE 登録を対にする。ドロップ通知だけでは送出・移動結果まで扱えない | 上流 Windows backend の HWND・OLE フック共存を検証。二重登録を避けられない場合は候補から外す |
| 窓・性能 | UI スレッドで全窓を駆動し、可視範囲だけ描画。巨大一覧の再レイアウト・非表示窓の再描画を測る | 窓別 view と可視行リストを構築。起動・GPU・アイドル・大量更新を同条件で測る。優位性は未確認 |
| 開発・配布 | Windows 配布経路と CI がある。GNU 向け静的検査と WSL 上での最終リンクは別判定 | 上流版を固定し、Windows SDK・シェーダー・ネイティブ依存を含むクリーンビルドを検証。独自パッチの維持費が選定に響く |

Arke は gpui-pre と gpui-pre-windows 0.3.11 をローカルパッチしている。PoC は未改変の上流を固定し、追加で必要な差分を入力・OLE・描画別に記録する。上流 GPUI は Apache-2.0、egui は MIT / Apache-2.0。実際に配る版の通知・推移依存を照合する。既存の nvim-rs 0.9.2 は LGPL の結合・再結合条件を確認し、成立しない場合は公開 Msgpack-RPC 仕様による独立クライアントを比較。Neovim バイナリ・フォントの通知も別に保持する。[GPUI 上流](https://github.com/zed-industries/zed/tree/main/crates/gpui)・[依存版と配布条件](../../research/arke/10-license.md)・[現行 CI](../../../.github/workflows/ci.yml)

## 所有と入力

GPUI 比較の対照版には Arke が指す Zed f816e1f を使う。Windows パッチには仮想ファイルのドロップ取得があり、単一行 IME には上流例を変更した Arke 側の実装がある。どちらも素の上流での実ファイル双方向転送や Neovim grid の IME の成立証拠にはならない。[Arke の依存宣言](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/Cargo.toml#L36-L43)・[IME 実装の由来](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/THIRD_PARTY_NOTICES.md#L7-L17)

アプリ単位の Neovim は軽量でも独立窓間で current window・モード・停止を共有する。窓単位は窓間移動時に undo の移送が必要。**タブ単位**なら窓を跨いでもプロセス・buffer・Neovim window の対応を保持できる。ペイン単位は停止範囲が最小だが、2 ペイン時にプロセスが増える。タブ内のモード分離が不成立ならペイン単位を次候補にする。

各 Pane に buffer と Neovim window を割当て、Tab の RPC キューで対象 window 選択と入力を順序付ける。Neovim が文字列・選択・編集 undo・モードの権威、UI が OS フォーカス・表示領域・未確定 IME の所有者。redraw を flush 単位で公開し、旧 view 世代の通知を新窓に描かない。合成中のキーを二重転送せず、確定文字だけを一度渡す。移動時は元の IME を確定または取消してから所有世代を替え、新窓の DPI でキャレット矩形を再計算する。[Neovim UI プロトコル](https://neovim.io/doc/user/api-ui-events/)

Filter 欄、Picker、検索、ごみ箱、プレビュー、標準モーダルは各操作面が入力を受け、閉じたら呼出元 Pane に戻す。通常一覧は Vim 入力を優先。編集 undo は Neovim、明示した FS undo は管理主体へ送る。leader・割当変更・解除・再読込と Help は同じ設定解決器を使う。単一タブ時も新規作成操作を残す。Clean で保存・入力・モーダルがないタブから監視を休止。Dirty は undo・モードを保てるまでエンジンを保持する。RPC 切断で当該タブの入力を止め、最後のチェックポイントから候補を開き、適用済み結果と照合する。

## 射影を経た編集

可視テキストとディスク全体の差分を取ると、Filter や折りたたみで消えた行が削除に見える。全件を buffer に置いて隠す方式では範囲置換が非表示行に届き得る。推奨は **基準ツリーの版＋可視行の対応表＋明示的な編集差分**。列挙時に実体・親・列挙完了範囲を記録し、表示世代ごとに操作可能行と文脈専用の祖先を区別する。行番号だけを ID にしない。extmark は対応の手掛かりであり、行複製・結合で一意でなくなれば保留する。

例えば A/B/C から B を隠し、A を A2 に置換した場合、候補は A の改名一件。新規行は親が一意に定まれば作成候補。祖先の削除・移動は非表示の子孫を含む再帰範囲を示し、不完全なら列挙し直す。Dirty 中の再射影は意図を基準 ID に戻してから行い、競合すれば旧表示を保持する。外部変更時は基準・意図・現 FS を三者照合。部分成功では確定項目だけ基準を進め、未適用行を Dirty、不明行を照合待ちにする。保存時の閉鎖は [操作結果](02-operation-engine.md) を待つ。
