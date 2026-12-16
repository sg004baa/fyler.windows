# Issue 104 Phase 4: 実装と Windows 受入

[ロードマップ](../ROADMAP.md) の 4a/4b と [Epic 04](../epics/04-explorer-replacement.md)・[Epic 07](../epics/07-workspace-management.md) を照合する。実機機能・性能検証は別工程。#105 の実媒体試験と Phase 3 の仕様変更を含めない。

| 対象 | 実装がある経路 | 残る実装・判断 | Windows 実機で確認 |
| --- | --- | --- | --- |
| N05 タブ・複数窓 | 上部タブ、1/2 ペイン、複製・復元・名前・ピン留め・一括終了、2 窓間の移動。承認・保存結果と Dirty を維持。 | 外部の起動元と窓の選び方、起動・終了の共通化を W05 と合わせる。ウィンドウ上限の変更はここに含めない。 | 同一 Neovim/Pane の保持、別窓の入力・ジョブ、混在 DPI、CorvusSKK。 |
| N06 ワークスペース・セッション | 明示保存と置換/追加/別窓、名前管理、起動時ワークスペース/セッション、利用不可のまま復元、Dirty 復旧候補。 | 保存・再読み込み・別窓の寿命・窓なしからの復帰を照合する。 | 既定 1 タブ、位置/比率、利用不可先、切断中の保存制限と再取得。 |
| W03 Explorer | 右クリックの任意の「Open in fyler」、以前の値を保持する記録、復元 CLI・状態表示。値の比較と書き込みを同じレジストリトランザクションにし、競合や TxR 拒否時に別方式で強行しない。 | 既定ハンドラーは別機能。通常フォルダー/ドライブ用の候補を `--preview-folder-handler` で読み取り専用確認。実際の既定切替・COM/CLI と Explorer 委譲は別途。 | 対応する Windows で TxR が動くこと、全ての既知のフォルダー起動経路、他アプリ競合、アップグレード、復元。 |
| W04 Win+E | 通常権限で起動した製品ウィンドウがある間のみ、明示設定で Win+E を受付。既定は無効、表示先はアクティブ化・新規タブ・新規窓を独立で設定可能。 | フォルダーハンドラーとは独立。常駐なしの完全終了時は Windows 標準のまま。OS の予約ホットキーを一般の登録 API で上書きできるとは仮定しない。 | 実キー、他キーマップとの競合、対象外キーに影響しないこと、解除・完全終了。 |
| W05 起動・寿命 | 同一ユーザー・ログオンに限定したパス/アクティブ化の受付、平常は最後の窓で完全終了。明示設定時は起動受付だけを残し、次の受付で GUI を再構成できる。 | ログオン登録、再帰・二重適用を防ぐ外部委譲。 | 同時起動、拒否/無応答、モニター選択とフォーカス、常駐時の資源、完全終了。 |
| D-08 配布 | インストーラーの任意メニュー、通常・サイレントの削除で設定/ワークスペース/Undo 保全。既存値を上書きしない解除。アンインストーラーは自身と同じ実行物の登録だけを復元し、別実行物は維持、確認不能は中止。更新で以前の opt-in を勝手に再選択しない。 | 登録先のパスを移す更新と、実行物が消失した場合の復旧手順。 | Inno Setup の更新/解除/衝突、ポータブルとの切替。配布各形式の手順。 |

レジストリの値は型・バイト列・存在を保存する。Windows [RegOpenKeyTransactedW](https://learn.microsoft.com/en-us/windows/win32/api/winreg/nf-winreg-regopenkeytransactedw) / [RegCreateKeyTransactedW](https://learn.microsoft.com/en-us/windows/win32/api/winreg/nf-winreg-regcreatekeytransactedw) で同じトランザクションの中で照合してから変更する。コミットに失敗しても元の値を証明する復旧記録は残し、競合時に登録を奪い返さない。Windows の [RegisterHotKey](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-registerhotkey) は Windows キーを含む組み合わせを OS 用としており、Win+E がそのまま取得できるとは扱わない。

5 窓は Q05 の計測条件で、設計済みの窓上限を理由だけで拡張しない。現状の計測と未実施条件は [Windows 照合表](issue-104-matrix.md) に分ける。

実機受入時に限り、使い捨て Windows プロファイルの設定で `win_e_while_running = true` を明示する。割当先は `win_e_open = "activate"`（既定）、`"tab"`、`"window"`。フックが登録できなければ Win+E を変更せず理由を表示する。押下（繰り返しを含む）から解放まで一回だけの要求とし、処理先に渡せない押下・修飾キーの異なる操作・注入された入力は通す。記録・転送するのは受理した一種類の起動要求だけで、キー列を保存しない。ウィンドウ上限時は追加を拒否する。この経路は Windows の実際のキーと併用ツールを試すまでは実機合格としない。

既定フォルダーハンドラーのプレビューは、HKCU の `Directory` と `Drive` のみを候補にする。既存の右クリック動作用の値を再利用しない。Microsoft の [既定動詞の説明](https://learn.microsoft.com/en-us/windows/win32/shell/context#extending-the-shortcut-menu-for-a-file-type) は既存の `open` を先に使う分岐も示しているため、候補の存在を実際の Explorer 委譲成功とは扱わない。このプレビューはバックアップ作成・キー変更・Explorer 呼出しを行わない。

`keep_running = true` を明示した Windows MSVC ビルドでは、最後の窓を通常の Dirty/ジョブ確認で閉じたあと、同一セッションの起動受付だけを残す。既定は `false`。通常の起動要求で GUI・Neovim・監視/索引等を作り直す。常駐受付中は `fyler.exe --exit-resident` で終了できる。表示中や受付済み要求があるとき、この操作は強制終了しない。`--start-resident` は同じ設定が有効なときだけ窓を開かずに受付を開始する。環境に既存の管理主体があれば何もしない。この操作自体はログオン登録を変更しない。
