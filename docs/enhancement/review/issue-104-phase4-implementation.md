# Issue 104 Phase 4: 実装と Windows 受入

[ロードマップ](../ROADMAP.md) の 4a/4b と [Epic 04](../epics/04-explorer-replacement.md)・[Epic 07](../epics/07-workspace-management.md) を照合する。実機機能・性能検証は別工程。#105 の実媒体試験と Phase 3 の仕様変更を含めない。

| 対象 | 実装がある経路 | 残る実装・判断 | Windows 実機で確認 |
| --- | --- | --- | --- |
| N05 タブ・複数窓 | 上部タブ、1/2 ペイン、複製・復元・名前・ピン留め・一括終了、2 窓間の移動。承認・保存結果と Dirty を維持。 | 外部の起動元の前景モニターを優先する。窓の実際のフォーカス移動は実機で確認。ウィンドウ上限の変更はここに含めない。 | 同一 Neovim/Pane の保持、別窓の入力・ジョブ、混在 DPI、CorvusSKK。 |
| N06 ワークスペース・セッション | 明示保存と置換/追加/別窓、名前管理、起動時ワークスペース/セッション、利用不可のまま復元、Dirty 復旧候補。 | 保存・再読み込み・別窓の寿命・窓なしからの復帰を照合する。 | 既定 1 タブ、位置/比率、利用不可先、切断中の保存制限と再取得。 |
| W03 Explorer | 右クリックの任意の「Open in fyler」、以前の値を保持する記録、復元 CLI・状態表示。値の比較と書き込みを同じレジストリトランザクションにし、競合や TxR 拒否時に別方式で強行しない。 | 既定ハンドラーは別機能。通常フォルダー/ドライブ用の候補を `--preview-folder-handler` で読み取り専用確認。通常フォルダー/ドライブの明示 COM・CLI 試行、未送信時の Explorer 委譲、COM の非ファイル選択を扱う。Windows の各起動経路・仮想選択での到達は未検証。 | 対応する Windows で TxR が動くこと、全ての既知のフォルダー起動経路、他アプリ競合、アップグレード、復元。 |
| W04 Win+E | 通常権限で起動している間は、明示設定で Win+E を受付（常駐中の窓なし状態を含む）。既定は無効、表示先はアクティブ化・新規タブ・新規窓を独立で設定可能。 | フォルダーハンドラーとは独立。常駐なしの完全終了時は Windows 標準のまま。OS の予約ホットキーを一般の登録 API で上書きできるとは仮定しない。 | 実キー、他キーマップとの競合、対象外キーに影響しないこと、解除・完全終了。 |
| W05 起動・寿命 | 同一ユーザー・ログオンに限定したパス/アクティブ化の受付、平常は最後の窓で完全終了。明示設定時は起動受付だけを残し、次の受付で GUI を再構成できる。 | 実機での終了・復帰・リソース解放は未検証。 | 同時起動、拒否/無応答、モニター選択とフォーカス、常駐時の資源、完全終了。 |
| D-08 配布 | インストーラーの任意メニュー、通常・サイレントの削除で設定/ワークスペース/Undo 保全。既存値を上書きしない解除。アンインストーラーは自身と同じ実行物の登録だけを復元し、別実行物は維持、確認不能は中止。更新で以前の opt-in を勝手に再選択しない。 | Inno の既知の旧実行先からは同一所有の登録だけを移行する。他実行物や競合がある登録を奪わない。 | Inno Setup の更新/解除/衝突、ポータブルとの切替。配布各形式の手順。 |

レジストリの値は型・バイト列・存在を保存する。Windows [RegOpenKeyTransactedW](https://learn.microsoft.com/en-us/windows/win32/api/winreg/nf-winreg-regopenkeytransactedw) / [RegCreateKeyTransactedW](https://learn.microsoft.com/en-us/windows/win32/api/winreg/nf-winreg-regcreatekeytransactedw) で同じトランザクションの中で照合してから変更する。コミットに失敗しても元の値を証明する復旧記録は残し、競合時に登録を奪い返さない。Windows の [RegisterHotKey](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-registerhotkey) は Windows キーを含む組み合わせを OS 用としており、Win+E がそのまま取得できるとは扱わない。

5 窓は Q05 の計測条件で、設計済みの窓上限を理由だけで拡張しない。現状の計測と未実施条件は [Windows 照合表](issue-104-matrix.md) に分ける。

実機受入時に限り、使い捨て Windows プロファイルの設定で `win_e_while_running = true` を明示する。割当先は `win_e_open = "activate"`（既定）、`"tab"`、`"window"`。フックが登録できなければ Win+E を変更せず理由を表示する。押下（繰り返しを含む）から解放まで一回だけの要求とし、処理先に渡せない押下・修飾キーの異なる操作・注入された入力は通す。記録・転送するのは受理した一種類の起動要求だけで、キー列を保存しない。ウィンドウ上限時は追加を拒否する。この経路は Windows の実際のキーと併用ツールを試すまでは実機合格としない。

既定フォルダーハンドラーのプレビューは、HKCU の `Directory` と `Drive` のみを候補にする。既存の右クリック動作用の値を再利用しない。Microsoft の [既定動詞の説明](https://learn.microsoft.com/en-us/windows/win32/shell/context#extending-the-shortcut-menu-for-a-file-type) は既存の `open` を先に使う分岐も示しているため、候補の存在を実際の Explorer 委譲成功とは扱わない。このプレビューはバックアップ作成・キー変更・Explorer 呼出しを行わない。

`keep_running = true` を明示した Windows MSVC ビルドでは、最後の窓を通常の Dirty/ジョブ確認で閉じたあと、同一セッションの起動受付だけを残す。既定は `false`。通常の起動要求で GUI・Neovim・監視/索引等を作り直す。常駐受付中は `fyler.exe --exit-resident` で終了できる。表示中や受付済み要求があるとき、この操作は強制終了しない。`--start-resident` は同じ設定が有効なときだけ窓を開かずに受付を開始する。環境に既存の管理主体があれば何もしない。この操作自体はログオン登録を変更しない。

ログオン受付も既定は無効。標準ユーザーの Windows MSVC 版で `keep_running = true` を有効にしてから、別操作の `--register-logon` を明示する。専用の現在ユーザー [Run 値](https://learn.microsoft.com/en-us/windows/win32/setupapi/run-and-runonce-registry-keys) がウィンドウを出さない開始命令を呼ぶ。状態は `--logon-status`、解除は `--restore-logon`。更新や再読み込みは自動登録しない。所有元と復旧ファイルはメニューとは別で、サイレントアンインストールも自分の登録だけを照合・復元する。

W03 の CLI 試行は自動的には有効にならない。使い捨て Windows VM で検証する際は、まず `--preview-folder-handler` で対象を確認する。通常ディレクトリとドライブの現在ユーザーの既定値だけを対象にする `--try-folder-handler` は、原本の型・値・存在を記録した後、既定値と専用動詞を同じトランザクションで変更する。専用動詞に競合コールバックがあれば開始せず、解除は `--restore-folder-handler`。状態 `--folder-handler-status` はレジストリに試行値があることと、Windows が実際にその動詞を選んだことを区別する。仮想の `Folder`、標準の `open`、UserChoice、PC 全体は変更しない。

既存の受付に対して一切書き込んでいないと分かる場合だけ、Shell からの要求を [SHOpenFolderAndSelectItems](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shopenfolderandselectitems) で Windows の Explorer に回す。これは対象を選択表示する API であり、既定動詞を呼び直さない。通常 CLI、送信着手後のタイムアウト、受付完了後の結果不明を自動で再実行しない。

COM を試すには、使い捨て Windows VM で `--preview-folder-com` を確認した後に `--try-folder-com`。CLI モード `--try-folder-handler` と同時には有効にせず、切替前に現在の試行を復元する。状態は `--folder-com-status`、復元は `--restore-folder-com`。インストール/アップグレードではどちらも有効にしない。

COM は Microsoft の [ExecuteCommand verb](https://learn.microsoft.com/en-us/windows/win32/shell/samples-executecommandverb) と同様に専用のプロセス外クラスを使う。同一 Windows ユーザーかつログオンの呼出しだけを受け付ける。一つの Shell 選択配列だけが入力で、パラメーターや作業ディレクトリをコマンドとして扱わない。通常ファイルシステム選択は既存の同一セッションの受付に渡し、仮想項目は同じ Shell 項目を Explorer に選択表示する。実際の COM 到達・ユーザー境界・復元は Windows 受入であり、本ブランチでは実行していない。

`keep_running` と Win+E を両方明示した場合、窓のない受付状態では Win+E で通常起動（既定の 1 ペイン、または通常設定の復元先）を行う。要求を受けられないときは Windows のキー動作を奪わない。ウィンドウ表示中は別の表示先設定に従う。移行時に押しっぱなしの E を新しい押下として扱わない。

競合のある通常復元は外部値と復旧記録を保持し、アンインストーラーを中止する。利用者が元の権利を明示解放する場合だけ、`--release-explorer-conflict`、`--release-folder-handler-conflict`、`--release-folder-com-conflict`、`--release-logon-conflict` を使う。旧記録を残してから、実行直前と一致する値だけを一括照合し、fyler が設定したままの値は元に戻し、他アプリが変えた値には手を触れない。その後でだけ別実行物の登録を改めて承認できる。自動修復・他アプリの登録の奪取・競合時の無断代替は行わない。

同じインストール先への上書き更新は登録を維持する。同じ Inno インストールから別パスへ更新する場合は、保存してある旧実行先と型付きの所有値がすべて一致した登録だけを移す。途中終了に備え、実行前に旧・新の両世代と元の復旧値を保持する。競合は変更せず復元資料を保持する。過去のインストール先情報がない場合や、別のポータブル実行物から切り替える場合は、旧登録の明示復元/解放から行う。古い実行物がなくても、信頼できる同じ版以降の fyler から管理者権限を使わず、明示の復元コマンドを使える（アンインストーラーの自動復元とは別）。フォルダーハンドラー、Win+E、ログオン、保持データを一括で無効化しない。Scoop/winget の別配布定義はこの変更では触らず、exe を削除する前の CLI 復元手順を使う。Windows クロス型検査はインストーラーの実行・電源断での永続性・配布経路の受入にはならない。

`:FylerExplorer` で現在のユーザーの登録を確認できる。F2 はメニュー、COM 試行、CLI 試行、ログオンの切替、F5 は状態の再取得。画面を開く・見る・切り替える操作は登録を変えない。選んだ項目の Ctrl+E（有効化）または Ctrl+R（復元）を確認したうえで、Ctrl+Y を押した場合にだけ変更する。Win+E と常駐は独立した設定ファイルの項目で、この画面から無断で同時に変更しない。
