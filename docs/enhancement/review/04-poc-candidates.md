# 技術検証候補

優先度 P0 は共通設計を左右する候補、P1 は該当機能の方式選定前に必要な候補。公開契約と静的コードで分かることを前提に、実機での成立条件を各項目で定義する。機能判断は採択済みで、方式選定・対応環境・閾値・未決の個別採否を検証する。対応 Windows のビルドとアーキテクチャは検証開始時に記録し、比較に使う Explorer・Arke の設定と版を固定する。 [開発者決定](07-developer-decisions.md)

<a id="p-01"></a>

## P-01 フォルダ登録・Win+E・復元

- **優先度・目的** P0。通常権限での起動経路、独立設定、完全終了中の呼出し、配布時の復元を判定する。Epic 04 W03–W05、Epic 07 O、Epic 09 W08。 [REV-007](01-findings.md#rev-007) [REV-008](01-findings.md#rev-008)
- **既知と不確実性** 公開 API は Shell の verb 実行と Explorer での選択を記述する。低レベルフックには設置側のメッセージループが必要で、処理遅延で外され得る。Windows は前景化を拒否し得る。Arke 固定コミットに登録・復元経路あり。Win+E 単独設定、Explorer アイコンへの影響、各呼出元の捕捉、配布ごとの復元は実機未確認。 [IExecuteCommand](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-iexecutecommand) [SHOpenFolderAndSelectItems](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shopenfolderandselectitems) [LowLevelKeyboardProc](https://learn.microsoft.com/en-us/windows/win32/winmsg/lowlevelkeyboardproc) [SetForegroundWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow) [Arke 登録処理](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/core/src/folder_handler.rs#L249-L324)
- **方法** 隔離したテスト用 Windows ユーザーで、無効／双方単独／双方有効、起動中／常駐／完全終了、Shell のフォルダ・ブラウザーの親表示・タスクバー・Win+E・複数選択・非対応 Shell 項目を組み合わせる。COM と CLI を比較し、IPC 受付遅延・フォールバック、第三者値の変更、更新・アンインストール・実行ファイル消失を観測する。
- **合否・影響** 対応と表明する経路で元要求を一度処理し、選択を保持。非対応では安全に委譲または制限を明示し、第三者値を失わず復元できること。設定依存や制約を隠す、再帰する、復元に失敗して回復経路もない場合は当該方式を不採用候補にする。適用範囲、既定動作、インストーラー要件に影響する。

<a id="p-02"></a>

## P-02 標準メニュー・Shell Host・操作結果

- **優先度・目的** P0。外部拡張を隔離した状態で標準操作と管理操作を振り分ける。Epic 01–03、05、08、09。 [REV-006](01-findings.md#rev-006)
- **既知と不確実性** owner-draw の処理にはメニューのメッセージ伝達がある。Arke の拡張ホストの存在は、fyler の統合メニュー内での描画・起動互換性を保証しない。Modern 専用項目、動的サブメニュー、標準プロパティの複数選択・UNC、正常ダイアログとハングの区別が未確認。 [IContextMenu3](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-icontextmenu3) [Shell 拡張ハンドラー](https://learn.microsoft.com/en-us/windows/win32/shell/handlers) [Arke のホスト処理](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/shell_host.rs#L975-L1019)
- **方法** 単一・混在・背景・ドライブ・UNC で、古典的な拡張、遅延、正常ダイアログ・異常終了を比較。既知変更 verb の管理経路と不明 verb の委譲を記録し、窓終了後にダイアログの回収と選択の陳腐化を確認する。
- **合否・影響** 拡張のロードと障害が本体から隔離され、正常な標準 UI を誤停止せず、結果不明を成功表示しないこと。識別できる変更が共通経路を迂回したり、ハング拡張が本体へ戻ったりする方式は不適合。標準補完と隔離境界、Windows 進捗 UI の適用範囲を決める。

<a id="p-03"></a>

## P-03 ごみ箱の復元・完全削除・消去

- **優先度・目的** P0。選択された Shell 項目を精確に扱い、標準の衝突解決で復元結果・保全・取消を確認する。Epic 01–03、08、09 W08。 [REV-011](01-findings.md#rev-011) [REV-012](01-findings.md#rev-012)
- **既知と不確実性** 一般の個別移動コールバックは結果と実際の作成項目を受け取る。バッチの HRESULT 成功だけでは中断を除外できない。消去 API はドライブまたは全ドライブを対象にできるが、項目別結果を返すインターフェースは文書化されていない。ごみ箱復元 verb がどの結果を返すかは未確認。 [PostMoveItem](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperationprogresssink-postmoveitem) [GetAnyOperationsAborted](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-getanyoperationsaborted) [SHEmptyRecycleBinW](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shemptyrecyclebinw)
- **方法** 同じ元パス、別アプリ由来、複数ドライブ、親消失、容量超過・ごみ箱非対応、権限制限、元場所衝突、途中取消、表示後の項目増加、取り外しを組み合わせる。標準 UI・観測結果・一覧再照合を並べて確認する。
- **合否・影響** 復元・削除範囲を確認でき、原本を無確認で破壊せず、項目ごとに確認済み結果か不明を返せること。復元を取り消す機能は W08-O の対象外。正常完了は既知の非 undo として通過し、不明なら D-03 の復旧障壁にする。確認表示前に固定した集合だけに作用すること。承認後の追加項目を巻き込む一括方式は不適合。ドライブ単位消去は要検証で、ごみ箱内部の直接操作は標準で成立しない場合のみ比較する。未承認項目の完全削除や誤った復元先は失敗。W08 の実行方式と非 undo 履歴の粒度に影響する。

<a id="p-04"></a>

## P-04 標準プレビュー・代替描画・安全性

- **優先度・目的** P1。Windows ハンドラー埋め込み、形式別機能、障害隔離、信頼ポリシーを比較する。Epic 03・05・06・08・09。 [REV-015](01-findings.md#rev-015)
- **既知と不確実性** 公式資料は別プロセスのサロゲートとホスト側の入力橋渡しを記述する。Explorer の MOTW/Internet Zone の制限を独自ホスト・形式別レンダラーが自動で継承する根拠はない。PDF のページ移動や画像回転の提供可否、ハンドラー再入・Wnd/DPI 適合性も要確認。 [Preview Handlers](https://learn.microsoft.com/en-us/windows/win32/shell/preview-handlers) [構築ガイド](https://learn.microsoft.com/en-us/windows/win32/shell/building-preview-handlers) [Explorer の既定動作](https://support.microsoft.com/en-us/servicing/os/windows/docs/2025/10/file-explorer-automatically-disables-the-preview-feature-for-files-downloaded-from-the-internet)
- **方法** ハンドラー有無、通常・MOTW・ネットワークゾーン・オンライン専用・壊れた入力を用意。HWND・DPI・キーボード、PDF 連続表示、画像パン・回転、テキストハイライト、急な対象切替・閉じる操作、プロセス異常を両表示で検証する。
- **合否・影響** 使用可能とした経路で基本機能を提供し、ホスト異常・切断時も一覧が応答し、暗黙ダウンロード・意図しない外部アクセス・権限外キャッシュ表示が発生しないこと。安全条件を満たせない経路は表示不可。隔離とレンダリング分担に影響する。

<a id="p-05"></a>

## P-05 ストレージ同一性・停止・安全な取り出し

- **優先度・目的** P0。USB/SMB で同一性、取消、結果不明、影響分離を確認する。Epic 01・02・04・06–09、Q02。 [REV-002](01-findings.md#rev-002) [REV-004](01-findings.md#rev-004)
- **既知と不確実性** ファイル ID は再利用され得る。ボリューム GUID 名とマウント状態も別の属性。同期・非同期 I/O の取消は実際の完了と別。CopyFile2 の停止・取消は出力の残り方が異なり、全媒体での停止時刻は未確認。 [ファイル ID の範囲](https://learn.microsoft.com/en-us/windows/desktop/api/fileapi/ns-fileapi-by_handle_file_information) [ボリュームの名前](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-volume) [CancelIoEx](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelioex) [CancelSynchronousIo](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelsynchronousio) [CopyFile2 の callback](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ne-winbase-copyfile2_message_action) [CM_Request_Device_EjectW](https://learn.microsoft.com/en-us/windows/win32/api/cfgmgr32/nf-cfgmgr32-cm_request_device_ejectw)
- **方法** 同一 USB のレター変更、別 USB、再フォーマット、複数パーティション、他アプリのハンドル、SMB の別名／認証失効／応答停止を試す。転送中の取消、取り出し、終了、待機ジョブ、再接続時の表示と実結果を観測する。
- **合否・影響** 同一性不明なら旧データを別媒体に適用しない。停止を確認するまで安全な取り出しや後続変更を許可せず、無関係な閲覧は継続し、予算が枯渇しても滞留資源が上限内。D-02 の許容条件を操作・媒体別に記録し、条件を満たせない経路は不適合。D-04 の明示強制終了では復旧情報を可能な限り保全する。再起動後は残存する未解決記録を検出し、安全性が確立するまで関連変更を制限できること。

<a id="p-06"></a>

## P-06 Neovim の複数窓・フィルター編集

- **優先度・目的** P0。Neovim を中心に、タブ移動・別窓・表示射影を実現できる方式を比較する。Epic 01・03–08。 [REV-001](01-findings.md#rev-001) [REV-005](01-findings.md#rev-005) [REV-016](01-findings.md#rev-016)
- **既知と不確実性** buffer update は changedtick 付き行差分を観測できる。複数の UI 接続は画面寸法を共有する。これらから複数窓の独立したモード・フォーカスや、射影からの構造編集の復元は保証されない。 [Neovim API](https://neovim.io/doc/user/api/) [UI protocol](https://neovim.io/doc/user/api-ui-events/)
- **方法** エンジン共有／分離と GUI 方式を最小構成で比較し、二窓と異なる DPI で Visual Block、Vim undo、タブ移動、フォーカス復帰、日本語 IME の未確定文字列・候補・確定を試す。Explorer と外部アプリ間で実ファイルのクリップボード・D&D を両方向に試す。表示対象の絞り込み・祖先を含む編集・外部更新・不完全列挙を通した計画を確認する。
- **合否・影響** 意図したバッファだけが変化し、Dirty・入力帰属・通常編集が保持され、非表示行の消失を差分化しないこと。不明な編集は安全に保留でき、遅延・プロセス資源を測定可能。日本語入力が退行せず、実ファイルの受け渡しの操作効果と結果が一致すること。Window/Pane 所有関係、GUI、編集モデルの選定に影響する。

<a id="p-07"></a>

## P-07 通常権限での全体検索と ACL

- **優先度・目的** P0。独自索引の通常権限経路、権限失効、任意サービスの価値を測る。Epic 04・06・08、Q05。 [REV-010](01-findings.md#rev-010) [REV-021](01-findings.md#rev-021)
- **既知と不確実性** USN の列挙・追跡はボリュームハンドルを使い、直接アクセスには権限上の条件がある。任意サービスなしの構築・増分・再走査の性能は未計測で、各 FS の代替経路が必要。 [FSCTL_ENUM_USN_DATA](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_enum_usn_data) [FSCTL_READ_USN_JOURNAL](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_read_usn_journal) [CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)
- **方法** 代表的な NTFS、外付け、SMB で通常列挙・差分追跡・任意サービスを比較。10 万・100 万・500 万件を候補に、冷／温、終了中変更、journal 欠落、停止不能 I/O、ACL 変更、索引破損を計測する。
- **合否・影響** 通常権限で部分結果と鮮度を示し、検証済みの範囲で基本検索が成立。索引・キャッシュ・件数から権限外情報が出ないことは必須。測定条件を揃え基準に届かなければ、高速化方式、対象範囲・鮮度の約束を再評価する。

<a id="p-08"></a>

## P-08 ZIP の公開・復旧・展開境界

- **優先度・目的** P0。実出力の公開点と永続記録、展開先保証と部分成功を確認する。Epic 01・02・08・09。 [REV-013](01-findings.md#rev-013) [REV-014](01-findings.md#rev-014)
- **既知と不確実性** 現行 ZIP 展開は項目名を検査し、出力を作ってストリームをコピーする。実行時の出力境界、取消・異常終了時の公開と記録の整合を新契約として検証する。 [現行 ZIP 展開](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/crates/fyler-fsops/src/extract.rs#L56-L117) [書込み経路](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/crates/fyler-fsops/src/extract.rs#L235-L270)
- **方法** 宛先の変更、同じ出力名になる項目、安全でない経路、ZIP64・Unicode、巨大入力、容量不足を準備。上書き退避・公開・結果記録の前後で中断や切断を注入し、Explorer の展開可否と実データを確認する。
- **合否・影響** 境界外への書込みゼロ、既存データの無断消失ゼロ。圧縮の未完成出力を公開せず、展開済み項目を正しく保持。副作用不明を通常再試行しない。共有ジャーナルの最小単位と対応 FS の選定に影響する。\n

<a id="p-09"></a>

## P-09 管理主体・権限・永続資産の引き継ぎ

- **優先度・目的** P0。D-06 の境界を保ったまま、IPC、単一起動、異常終了後の復旧所有権を扱えるか比較する。Epic 01・02・04・07。 [REV-009](01-findings.md#rev-009)
- **既知と不確実性** Arke にユーザーとセッションを含む名前付きパイプの経路がある。fyler の権限検証、実効権限の異なる起動、セッション ID 再利用時の資産移譲、共有保存の整合は別に成立性を確認する。 [Arke の単一起動](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/app/src/instance.rs#L1-L29)
- **方法** 同一ユーザーの別ログオン、通常・昇格、応答なし、再起動・再ログオン、異常終了からの同時再開を試す。受付先識別、アクセス拒否、管理権の競合、設定・ワークスペースの同時書込み、同じ履歴からの undo／復旧要求を観測する。
- **合否・影響** セッション外の IPC と権限迂回を拒否し、既存主体の無応答時も独立した変更を開始しない。通常権限の管理主体を維持し、安全に所有を引き継いだ一主体だけが復旧・undo を実行する。共有保存の破損や無断上書きがない。管理権の移譲、権限・保存設計の選定に影響する。

<a id="p-10"></a>

## P-10 編集・操作の耐久性と配布時の保全

- **優先度・目的** P0。D-01・D-04・D-08 のチェックポイント、変更の記録、障害時の資産分離と配布時の保全が成立するか比較する。Epic 01・02・04・07–09、Q03。 [REV-001](01-findings.md#rev-001) [REV-017](01-findings.md#rev-017)
- **既知と不確実性** 現行 fyler の journal・アンインストーラーは比較基準。Arke の Shell 復元は失敗時にバックアップを残す経路を持つ。プロセス終了と電源断の保証範囲、検知可能な記録損傷、配布ごとの実行・復元順、容量確保は未検証。 [現行 journal](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/crates/fyler-app/src/undo_journal.rs#L124-L165) [Arke の Shell 登録復元](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/core/src/folder_handler.rs#L609-L647)
- **方法** 承認済み記録、変更、結果記録、退避の各境界でプロセス終了・書込み失敗・空き容量不足を注入する。電源断を模した永続性検証は環境と保証を区別する。更新・対話／サイレントアンインストール・ポータブル、Shell 登録復元失敗、全データ削除時の稼働中・停止未確認を検証する。
- **合否・影響** 永続化済みチェックポイントを識別でき、結果不明と適用済みの再実行を防ぐ。破損原本と未解決の退避を保持し、記録不要の読取りは継続する。必要な容量を確保できない場合は変更を拒否する。サイレントアンインストールや登録復元失敗でも保全対象を保持し、停止未確認中の削除を禁止する。未達の保証は失敗条件を記録し、対応範囲・方式の選定へ戻す。

P-06/02/05/10/09 と G/N/M の結合試験、P-01/03/04/07/08 の引き継ぎは [Phase 0 の検証表](../architecture/poc-results/README.md) を参照。
