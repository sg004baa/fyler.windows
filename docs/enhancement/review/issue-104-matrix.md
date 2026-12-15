# #104 Windows 受入の照合表

[製品版のビルド・使い捨て VM の手順](issue-104-windows.md) と [必須シナリオ](05-acceptance-test-gaps.md) の対応。**この表は合格報告ではない。** 前段階の試験や別ビルドの結果を新しい実行物に転記しない。

`verify-104-windows.ps1` の標準実行を「基本」、`-WithShell` を「Shell」、`-WithInstaller` を「導入」と記す。右欄は製品の画面から別に実施する。各行に Git commit、実行物の SHA-256、ビルド条件、Windows/Neovim 版、生成した fixture、結果、残件の証拠を対応させる。未実施・失敗・対象外を分け、実 USB / SMB は [#105](https://github.com/sg004baa/fyler.windows/issues/105) と分離する。

| ID | 自動確認の入口・実装済み部分 | この実行物でまだ必要な証拠・制限 |
| --- | --- | --- |
| 01 | 基本: `pane_runtime::workspaces` 編集中の置換、保存中止、変更後の破棄拒否、部分成功時の分割タブ保持 | 複数の保存を途中で中止したとき、成功分を残し他の編集・ジョブを保全。切断、最終窓の終了取消、独立作業を確認。 |
| 02 | Shell: `save_host_process` 承認済みの実体・親・宛先の再確認 | 別窓の競合、承認後の差し替え、処分方法変更時の再承認。 |
| 03 | 基本: `undo_journal`、`save_host::recycle` の既知と不明。Shell: 適用・部分結果 | 操作の種類をまたぎ、再起動後のキーで既知の非 Undo は飛ばし、不明時には止まること。 |
| 04 | Shell: 子の取消・所有者消失・Host 再接続 | 停止不能、取り出し、強制終了・復旧中の多重適用防止。試験用媒体は #105。 |
| 05 | 基本: `save_flow::filter`、`save_flow::tests::filter` と実 Neovim | 絞り込み中の非表示項目、Vim undo と Visual Block。Filter は展開済みの行と保護された祖先のみ。未読込の枝は対象外。 |
| 06 | 基本: `shell_icons` の表示キーと上限、Windows 種別アイコンの画素。Shell: 操作の承認と記録 | 2 窓でのアイコン反映・高 DPI・クラウド未取得、標準メニュー表示中の編集、Properties の正常応答と停止を分け、所有窓以外の応答を確認。 |
| 07 | 基本: `launch`、`launch_broker`、`pane_runtime::external`、非連続選択 | 同時コールドスタート、応答消失、復元競合、隠し項目、終了競合を別プロセスで試す。 |
| 08 | 基本: 同一ログオンでのパス専用 IPC、設定保存 | 別ログオン・昇格側との相互拒否、復旧・Undo・ワークスペース同時保存。 |
| 09 | 基本: `picker` の置換・遅延・期限・同名別ルートと `preview_process` | ACL 喪失、通知欠落、遅い別ルート時に名前・件数・プレビューを照合。現在の索引は開いたルートのメモリ内のみ。 |
| 10 | 基本: 表示時の固定集合。Shell: 同名項目の復元・消去 | 空の VM で確認画面表示後、承認の前後に追加した生成項目をどちらも残す。外部復元、衝突・取消も別試行。 |
| 11 | 基本: `compress` / `extract`。Shell: `save_host::transport` 公開前後の停止、記録と未着手分 | 製品 UI で保存先境界、容量不足、既存出力、途中停止からの復旧を照合。 |
| 12 | 基本: `preview` と子プロセスの読取・置換拒否 | MOTW、Internet Zone、クラウド項目、停止・閉鎖後の古い表示と通信。PDF は 3 ページ以内の連続表示とジャンプの実画面。汎用ハンドラーは未接続。 |
| 13 | 基本: `window_layout`、タブとペイン別 Neovim の統合 | 異なる DPI、IME、Visual Block のまま移動し、各一時画面の終了時に意図しないキーや変更がないこと。 |
| 14 | 基本: `explorer_registration` の模擬値、復旧・チェックポイント。導入: D-08 既定保全 | 実 VM で破損・容量枯渇、更新、他者値、登録復元失敗。既定ハンドラー・COM・Win+E・全データ削除は対象に含まれない。 |
| 15 | 基本: ペインの選択とキー。Shell: 生成ファイルの転送・復旧 | 双方向の Explorer / 外部アプリ、仮想項目、Open With、D&D の返却効果と実体。 |
| 16 | 後述の計測補助。GUI 実測値は未取得 | 項目数、索引状態、プレビュー、ZIP、複数窓、低速媒体を単独と複合で比較。予算は基準実測後に判断。 |
| 17 | 基本: `save_host_process::vim_range_substitution` で実 Neovim の範囲置換、編集 undo、再編集、:w、計画照合、子 Host、保存後の u と実操作 Undo。除外ファイルを含めて識別子・内容を照合。Shell: 削除と復元 | 製品キーで範囲編集、承認前実体不変、保存後のファイル Undo を比較。 |
| 18 | 基本: 実 Neovim のブックマーク・Picker・端末要求、折り畳み先の選択、起動前の作業先、実 Git の未追跡表示。外部の端末は起動しない。 | Git 状態・ブランチ、選択先の端末、移動履歴、転送と検索の往復。 |
| 19 | 基本: 実 Neovim に対する確定文字と遅延モード検査 | CorvusSKK の実入力・候補・取消・確定。IME OFF と SKK ASCII を分け、物理 Space の発火先と回数を確認。 |
| 20 | 基本: 生成設定で leader と割当を変更し、Help の照合・再読込・新規 Neovim で単発発火、他のペインで編集があれば置換を拒否 | leader・設定変更、再読込と再起動後に Help と動作を突合。 |
| 21 | 基本: `config` と `session` の破損時保全、タブ配置・名前付き保存と明示パス。導入: 生成した 8 資産 | 旧版の設定・復旧候補と共存させ、起動順序・復元後の画面と実際の Undo を確認。 |
| 22 | 基本: `dirty_checkpoint`。Shell: 中断後の履歴と未着手項目 | チェックポイント・承認・操作・結果同期の境界ごとに停止し、再起動時に照合する。自動再生は失敗。 |

## Q02 / Q03 / Q05 と AT-16

[計測条件と残試験](../architecture/06-baseline-and-performance.md) を参照。以下は使い捨て VM の非昇格アカウントで、同じ checkout の基本試験後に実施する。導入試験のダミーデータが残る状態では実行しない。毎回 manifest の SHA-256 を基本試験ログと突合する。

```powershell
# まず 100 件で 1 回。画面を開いたまま待ち、指示が出たら通常終了する。
pwsh -NoProfile -File ./scripts/measure-104-windows.ps1 -DisposableVm

# 十分な容量のある専用 VM でのみ。10 万件生成は計測外。初回 + 温起動 20 回。
pwsh -NoProfile -File ./scripts/measure-104-windows.ps1 -DisposableVm -Count 100000 -Runs 21 -Seconds 60

# 実際に表示された出力先を指定。採取済み CSV の読取だけなら Windows 以外でも可。
$dir = Read-Host 'Evidence directory'
./scripts/measure-104-windows.ps1 -Analyze (Join-Path $dir trials.csv) | Format-Table -AutoSize
```

- 生成ディレクトリで通常の `fyler.exe` を開き、親・子の CPU 時間、Working Set、Private Bytes、ハンドル数を約 1 秒ごとに `resources.csv` に記録する。短命の子を見逃すことがあり、ピークは観測値。失敗した試行をゼロで記録しない。プロセスの強制終了や試験データの自動削除はしない。
- `ObservedHwndMs` はプロセス起動要求から最初にウィンドウハンドルを検知するまでの時間。操作可能・描画・present までの時間ではない。初回は OS キャッシュ不明。再起動を挟む冷起動や 60 秒アイドルを挟む 30 サイクルは別途記録する。
- 操作と画面の同期記録から別途求めた `InputPresentMs` と `FirstInteractiveMs` は、対応する試行の CSV のコピーにだけ追記する。値は非負のミリ秒、小数点はピリオド。欠測は空欄にして理由を残す。条件・ハッシュ・件数ごとに原値、観測数、欠測数、中央値、nearest-rank p95、最大を確認する。
- Q02 の停止遅延と Q03 の破損・制限容量下での保全は別途確認する。Q05 の GPU、5 窓条件、100 万 / 500 万件の永続索引、実機の入力から表示までの値を、このスクリプトでは取得しない。現在は 2 窓上限のため 5 窓試験は未達。集計の自己試験は `-SelfTest` のみ。
