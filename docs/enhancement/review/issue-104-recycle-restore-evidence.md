# Issue 104: ごみ箱から復元した結果の証拠と Undo の境界

承認した Shell 項目の解析 ID、復元前の通常ファイル ID と属性、同じボリューム上の元の親の実体を照合する。復元後、承認したごみ箱項目と物理パスが消え、通常ファイルが元の親に同じ ID・属性で戻った場合だけ、個別の復元証拠を既存のジャーナルに同期する。競合・途中切断・説明できない結果を成功として再実行しない。通常ファイル以外の復元や証拠を採れなかった既知の結果は、従来どおり Undo を生成しない。

この証拠は **自動 Undo ではない**。現在の `RemoveCreated` は直前にパスとファイルを照合しても、実際のごみ箱移動はパスベースの API に渡す。別ファイルへ差し替わる窓や、対象を確実にごみ箱へ戻せることを証明できないので、復元を取り消す用途には用いない。復元の証拠から永久削除、最新の同名ごみ箱項目の選択、フォルダー全体の逆操作、再試行は行わない。

## 独立して再現できる検証

- `cargo test --locked -p fyler-fsops --lib restore_evidence`: 生成した普通のファイル・親を検証。内容変更、別ファイルの置換、同じ実体が別の親に移った場合を拒否する。ごみ箱には触れない。
- `cargo test --locked -p fyler-app --bin fyler save_host::recycle::tests`: 生成ジャーナルで既知の証拠を同期しても Undo が現れないこと、未知結果からの再試行禁止を検査する。Shell は呼ばない。
- 将来の実機試験は個人のごみ箱ではなく、使い捨て Windows VM の標準ユーザーとテスト専用の NTFS 媒体で行う。内容の異なる同名の生成ファイル 2 つを用意し、片方を選択して復元する。承認 ID だけが消えたこと、復元前後のファイルと親 ID、復元済みファイルの内容、ジャーナルの証拠を突合する。空の一覧やログだけで成功とせず、同名の未選択行の保存を確認する。
- 逆操作を製品で有効化する前に、実際の削除対象をハンドルまたは同等の証明で固定したリサイクル専用経路を用意する。検証後・処理直前のファイル/親差し替え、ごみ箱が利用不可/満杯、別ボリューム、途中切断、ユーザー取消で、別実体も原本も永久削除しないことを同じ生成 VM で確認する。逆操作も個別承認・永続ログ・未知時停止が必要。試験を通すまで Undo 未達として扱う。

## 設計と、実装として残る部分

- 復元先の親は標準 Shell に渡す間もハンドルで固定する。確認できる衝突・親消失は、別名や上書きへ切り替えず当該行だけをスキップする。他の承認済み項目は継続。実行後に起きた結果不明をスキップとは呼ばない。
- 製品の Host は復元前の承認 Shell ID/パス、元の親の ID、復元されたファイルの ID、ボリュームがすべて一致したときだけ証拠を記録する。異なる証拠は「結果不明」で止める。復元結果に保存した証拠件数を表示するが、Undo ボタンは有効化しない。
- 生成ファイルだけで、確定した Host 結果から行番号で同じ証拠を再取得 → レビュー → 承認した組を再比較 → 共通 Host ロック → 実行直前の同一性確認 → 同じ行に一度だけ実行を許す同期済みマーカー → 開始・戻り値を同期記録、を通す。途中で結果を証明できない場合は復旧記録を残し、既知の前進操作にも自動リプレイしない。これは OS ごみ箱へ書かない生成バックエンドで、Windows 製品の逆操作は未実装。
- [ITransferSource::RecycleItem](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-itransfersource-recycleitem) は削除ではなくリサイクル専用だが、入力は既に検証したファイルハンドルではなく `IShellItem`。[IFileOperation::DeleteItem](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-deleteitem) と [FOFX_RECYCLEONDELETE](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-setoperationflags) にも同じ対象の固定問題がある。事後の `IShellItem` やコールバックで差し替えを知っても誤った物への操作を取り消せない。[IFileSystemBindData2](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ifilesystembinddata2) は名前解析の最適化であり、この拘束を追加する契約ではない。
- [FileRenameInfo](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_rename_info) は元のファイルをハンドルで固定し、置換禁止で移動できる。ただし OS ごみ箱の元の場所を指定できない。同一ボリュームの専用フォルダーに移してから Shell に渡すと Explorer 上の復元先が専用フォルダーになり、Shell が別の DELETE ハンドルを開くために保護を外すと、ハンドルからパスへの取り違えも残る。現在の通常削除の staging を転用しない。
- 推奨は、Windows ごみ箱と本来の復元先を保証する現仕様では、この組を同時に満たす OS 契約を確認するまで自動逆操作を無効とすること。確実に固定できる代案は、安全な同一ボリュームの一時退避と fyler の復旧メニューに限定する補償操作だが、Windows ごみ箱へ戻す機能ではない。採用するなら、用途・保存先・寿命・回復手順を別途合意する。
