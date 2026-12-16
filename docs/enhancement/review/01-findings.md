# 指摘一覧

## 開発者判断反映後の状況

仕様上解決済みは9件、アーキテクチャ設計は6件、PoC は5件、詳細設計は1件。仕様上解決済みの9件にも技術設計・実機検証は残る。この表が現在の追跡先であり、下の個別指摘には基準コミット時点の根拠・解決候補・当時の推奨を記録している。 [確定判断](07-developer-decisions.md) [全体設計](03-architecture-questions.md) [PoC](04-poc-candidates.md) [横断受入](05-acceptance-test-gaps.md)

| 指摘 | 現在の状態 | 解決内容・次の確認 |
| --- | --- | --- |
| [REV-001](#rev-001) | 仕様上解決済み | D-01。保存成功まで閉鎖を保留し、部分成功と編集意図を照合する。チェックポイントとクラッシュ順序は A-03・A-06、AT-01・AT-22。 |
| [REV-002](#rev-002) | 仕様上解決済み | D-02 C。変更直前に検証し、意図・安全性の実質的な変化で再承認。残余リスクは条件付き。方式と媒体は A-01・A-02、P-05、AT-02。 |
| [REV-003](#rev-003) | 仕様上解決済み | D-03 D。実変更順を基準に、正常完了した非 undo と未解決の障壁を区別。順序・永続記録の実現は A-06、AT-03。 |
| [REV-004](#rev-004) | 仕様上解決済み | D-04。実停止と記録まで排他を維持。警告付きの明示強制終了は例外。停止根拠と強制終了後の照合は A-05、P-05・P-10、AT-04。 |
| [REV-005](#rev-005) | アーキテクチャ設計 | FS 基準、表示射影、編集意図の分離と Neovim の操作列からの復元を比較する。A-03、P-06、AT-05。 |
| [REV-006](#rev-006) | 仕様上解決済み | D-05。既知の管理変更は共通経路に集約し、未知の verb・標準プロパティは外部扱い。識別と補完経路は A-07、P-02、AT-06。 |
| [REV-007](#rev-007) | PoC | Win+E・フォルダ登録・完全終了・配布復元を Windows ビルドと起動経路ごとに検証する。P-01、AT-07。 |
| [REV-008](#rev-008) | アーキテクチャ設計 | 起動要求の受理・表示権限・遅延応答・復元順序を設計する。A-08、P-01、AT-07。 |
| [REV-009](#rev-009) | 仕様上解決済み | D-06。論理順序はセッション単位、永続資産はユーザー・端末帰属。安全な引き継ぎと権限確認は A-08、P-09、AT-08。 |
| [REV-010](#rev-010) | アーキテクチャ設計 | 権限変更時の索引・件数・履歴・キャッシュの可視性と無効化を設計する。A-09、P-07、AT-09。 |
| [REV-011](#rev-011) | 仕様上解決済み | D-07。確認表示前に集合を固定し、後から追加された項目を除外。標準経路とドライブ単位は P-03、AT-10。 |
| [REV-012](#rev-012) | PoC | ごみ箱復元の個別結果・衝突・履歴の根拠を検証する。復元自体の undo は W08-O の対象外。P-03、AT-10。 |
| [REV-013](#rev-013) | アーキテクチャ設計 | ZIP の公開と記録の最小単位、部分成功・退避の復旧を定義する。A-01・A-06、P-08、AT-11。 |
| [REV-014](#rev-014) | アーキテクチャ設計 | ZIP の実書込み先・同じ出力名・公開境界の保証を方式比較する。A-02、P-08、AT-11。 |
| [REV-015](#rev-015) | PoC | 標準ハンドラー・代替描画・信頼ポリシー・隔離を実機検証する。P-04、AT-12。 |
| [REV-016](#rev-016) | PoC | 複数窓の Neovim、タブ移動、IME、フォーカスの成立性を検証する。P-06、AT-13・AT-19。 |
| [REV-017](#rev-017) | 仕様上解決済み | D-08。復旧資産の既定保全、記録不能時の拒否、破損・配布時の扱いを確定。A-06、P-10、AT-14。 |
| [REV-018](#rev-018) | 仕様上解決済み | D-09。基本フローとカスタマイズ性を継承し、旧版互換は要求しない。棚卸しと AT-15・AT-17〜AT-22 で検証。 |
| [REV-019](#rev-019) | アーキテクチャ設計 | Phase 0 への Q02・Q03・Q05 の適用を明記済み。実測・閾値・予算・到達条件の具体化は A-10、AT-16。 |
| [REV-020](#rev-020) | 詳細設計 | 明示選択を既存フィルター・折りたたみ・Dirty と両立する表示方法を選ぶ。A-04、AT-07。 |
| [REV-021](#rev-021) | PoC | 標準ユーザーの初回・更新・温検索の速度と ACL、任意サービスの効果を測る。P-07、AT-16。 |

21件のうち、追加の開発者判断が現時点で進行を止めているものは0件。匿名フィードバックの廃止は棚卸し側の未決。ごみ箱内部構造の直接操作、復旧記録を不要とする例外、PoC の結果による確定要件・スコープの変更が必要になった場合は開発者判断に戻す。 [未決事項と判断条件](07-developer-decisions.md#残る判断)

## レビュー時点の指摘

Severity、Resolution Phase、Confidence はレビュー時点の分類。個別指摘の「開発者判断」は当時の検討点を示す。発生シナリオはレビューで組み立てた検証条件。記載した実害は発生し得る影響であり、実測結果は [PoC 候補](04-poc-candidates.md) の判定条件で確認する。根拠リンクは基準コミットの該当セクション・行を指す。

| Severity | 件数 | Resolution Phase | 件数 |
| --- | ---: | --- | ---: |
| Critical | 6 | Specification | 9 |
| High | 13 | Architecture | 6 |
| Medium | 2 | PoC | 5 |
| Low | 0 | Detailed Design | 1 |
| | | Implementation / Test | 0 |

<a id="rev-001"></a>

### REV-001: 保存で閉じるときの編集意図の引き継ぎ

- Severity: Critical
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・07・08
- 関連する機能 ID・意思決定 ID: 01 H–I / F08、02 N–Q / F03、07 J–M・P・V / N05・N06、08 H–J / S01
- 根拠となるドキュメント・セクション・行番号: [Epic 07 L64–66](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L64-L66)、[Epic 07 L92–98](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L92-L98)、[Epic 02 L41–58](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L41-L58)、[Epic 02 L73–75](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L73-L75)、[Epic 08 L53–57](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L53-L57)、[Epic 01 L45–52](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L45-L52)

#### 問題

保存を選んだ後、承認待ち・キュー待ち・部分成功のどこでタブを閉じられるか、Dirty 復旧候補とジョブが同じ意図を持つ場合の優先関係がない。オフライン中は保存禁止で、通常の「保存／破棄／キャンセル」のうち保存を選べない。

#### 再現・発生シナリオ

USB 上の Dirty タブを含むワークスペースを置換する。保存を承認した直後に切断し、最後の窓の終了を選ぶ。再起動時はパス指定で別場所を開く。

#### 影響

保留中の編集を失うか、既に適用した rename 等を Dirty 復旧から二重適用する。終了の取消後に閉じたタブが戻らない場合もある。

#### 解決候補

保存の確定まで閉じるのを保留する。早く閉じる方式では、復旧可能な引き継ぎを確定し、残った編集とジョブの副作用を照合できる必要がある。

#### 推奨

保存成功まで閉じる対象を保持する。失敗・結果不明なら残る意図への導線を維持し、切断中は保存不可の理由と破棄・中止を提示する。承認と保存完了を別イベントにする。

#### 開発者判断

保存成功前に閉じられる条件、複数タブの一括終了が途中で止まった場合の扱い、Dirty 復旧で保証する保存到達点を決める。[D-01](07-developer-decisions.md#d-01)。

<a id="rev-002"></a>

### REV-002: 承認済みの対象を変更直前まで保証する境界

- Severity: Critical
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・03・06・08・09
- 関連する機能 ID・意思決定 ID: 01 F–I / F05・F07・F08、02 N–O / F03、03 D–F / W01、06 U・X / N02、08 E–J / S01、09 V・AA–AC / F09
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L29–32](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L29-L32)、[Epic 01 L38–52](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L38-L52)、[Epic 02 L41–58](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L41-L58)、[Epic 03 L60–76](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L60-L76)、[Epic 06 L88–92](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L88-L92)、[Epic 08 L50–57](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L50-L57)、[Epic 09 L73–84](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L73-L84)

#### 問題

実行前の再検証は決まっている。何を承認内容の変更とみなし、最終チェックから副作用まで対象同一性を確認できない操作をどこまで許すかは未定。ペインが別でも対象が重なり得る。

#### 再現・発生シナリオ

別窓の二つのジョブが同じファイルを参照し、先行ジョブがその名前を解放する。後続の再検証後に外部から同名ファイルが入り、同じ出力先も置換される。

#### 影響

古い承認が別の実体に適用され、上書き・削除や誤った undo が起こり得る。

#### 解決候補

事前検証の一致を採用する案は対応経路を広げやすい。副作用時点のガードで裏付けられる経路だけを管理操作にする案は、一部の API・媒体で操作制限を要する。

#### 推奨

変更対象、親・宛先、衝突解決、再帰影響範囲、破壊性が変われば再計画・再承認とする。同一性が不明または安全に保証できない変更は保留・拒否する。変化のない待機計画に追加確認は不要とする。

#### 開発者判断

再承認が必要な差分と同一性を確かめられない場合の許容範囲を決める。識別方法・ガード技術は設計と PoC に委ねる。[D-02](07-developer-decisions.md#d-02)。

<a id="rev-003"></a>

### REV-003: LIFO の順序と非 undo・未解決操作の扱い

- Severity: High
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・03・08・09
- 関連する機能 ID・意思決定 ID: 01 A–C・E・H–I / F05・F08、02 R–S / F04、03 F / W01、08 AD / Q02、09 L・O / W08
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L27–36](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L27-L36)、[Epic 01 L45–51](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L45-L51)、[Epic 01 L64–70](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L64-L70)、[Epic 02 L77–94](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L77-L94)、[Epic 03 L71–76](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L71-L76)、[Epic 08 L79–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L79-L83)、[Epic 09 L62–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L62-L68)

#### 問題

最新ジョブ、最新の実変更、最新の安全に戻せる変更のどれが LIFO の先頭か未決。非 undo 操作、復旧未解決、部分 undo、再試行の履歴への追加で意味が異なる。

#### 再現・発生シナリオ

コピー A、無関係なごみ箱消去 B、A の出力に触れた可能性がある中断 C の順に発生し、再起動後に別窓で u を押す。その後 C の安全な一部を復旧する。

#### 影響

常に止めると日常的な消去で過去の undo が使えなくなる。一律に飛ばすと先行成果物や未解決副作用を壊す。

#### 解決候補

全履歴を厳密な障壁にする、逆操作可能な履歴だけを積む、影響が独立と判断できる履歴のみ順序上通過する、の選択肢がある。

#### 推奨

確定した実変更の順で undo を管理し、独立性が確認できる非 undo 操作だけ通過する。重複・範囲不明・部分 undo 未解決は理由を表示して止める。再試行の新規変更は発生順で積む。

#### 開発者判断

順序基準、障壁、部分 undo 後に進める条件を決める。[D-03](07-developer-decisions.md#d-03)。

<a id="rev-004"></a>

### REV-004: 停止未確認時の終了・取り出し・後続実行

- Severity: High
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・03・04・07・08
- 関連する機能 ID・意思決定 ID: 01 H–I / F08、02 L–Q / F02・F03、03 Q / Q01、04 M–N / W05、07 J・M / N05、08 N–R・AA–AD / S02・Q02
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L45–52](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L45-L52)、[Epic 02 L31–45](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L31-L45)、[Epic 02 L60–75](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L60-L75)、[Epic 03 L118–122](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L118-L122)、[Epic 04 L69–74](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L69-L74)、[Epic 07 L53–65](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L53-L65)、[Epic 08 L59–66](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L59-L66)、[Epic 08 L76–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L83)

#### 問題

UI の待機打切り、停止確認、実結果の確定が別である一方、停止がいつまでも確認できない場合の通常終了・排他解除の優先順位がない。別ストレージの読み取り継続と、後続変更ジョブの開放も区別が必要。

#### 再現・発生シナリオ

外部ディスクと SMB 間の転送が停止を返さない。取消・取り出し要求が同時にあり、別ディスクのジョブが待機中に最後の窓を閉じる。取り出し準備中に当該タブの Dirty 保存も要求される。

#### 影響

取り出し成功の誤表示、遅延した副作用との並行変更、あるいは永久に見える終了待ちが起きる。

#### 解決候補

停止未確認の間は変更ゲートを維持する。限定的に後続を動かすには現行の全体直列方針を見直す必要がある。通常終了とは別に、復旧前提の明示的な終了経路を用意する案もある。

#### 推奨

停止確認前は変更ジョブを開放せず、安全な取り出しを成立させない。無関係な閲覧は継続する。取り出し前の保存は凍結前の明示段階で扱い、停止未確認時は取り出し中止・終了取消を常に選べるようにする。

#### 開発者判断

通常終了と復旧前提の終了の提供範囲、停止未確認時の待機ジョブの扱いを決める。[D-04](07-developer-decisions.md#d-04)。

<a id="rev-005"></a>

### REV-005: フィルター射影と Neovim の構造編集

- Severity: High
- Resolution Phase: Architecture
- Confidence: High
- 関連 Epic: 01・06・07・08
- 関連する機能 ID・意思決定 ID: 01 G–I / F07・F08、06 Q–S / N04、07 K・P / N05、08 I・Y–Z / S01・Q02
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L23–25](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L23-L25)、[Epic 06 L70–77](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L70-L77)、[Epic 06 L94–106](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L94-L106)、[Epic 07 L61–66](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L61-L66)、[Epic 07 L92–97](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L92-L97)、[Epic 08 L76–81](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L81)

#### 問題

非表示項目を消さない方針は確定済み。行の消失・親子関係や複製を編集意図に戻せるかは基盤設計に依存する。たとえば祖先を子孫との間に表示するツリーで、表示上の行範囲と FS の再帰範囲は一致しない。

#### 再現・発生シナリオ

画像だけを表示して親の日付フォルダを rename する。同時に別の窓で非表示ファイルが追加され、フィルター切替後に Visual Block の編集を undo して保存する。

#### 影響

表示状態を差分の入力に流用すると削除や移動の誤解釈を招く。逆に編集手法を一律に制限すると Vim のバッチ編集が損なわれる。

#### 解決候補

基準と射影を分け、編集の発生元を識別できるモデルとする。Dirty 中の射影変更を一時保留する案は簡易だが、対象を絞り直しながら編集する操作が制約される。

#### 推奨

基準・射影・編集差分を区別し、曖昧な構造編集では意図と実影響を表示して解決を求める。Phase 0 で実際の Neovim 操作列を使い差分生成まで確認する。

#### 開発者判断

確定要件を保った設計比較で進められる。フィルター編集や通常の Vim 操作の縮小が必要と判明した場合に限り仕様判断を戻す。

<a id="rev-006"></a>

### REV-006: Shell 標準メニュー補完での管理経路の迂回

- Severity: High
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・03・06・08・09
- 関連する機能 ID・意思決定 ID: 01 H–I / F08、02 N・R / F03・F04、03 A・D–F・O–R / W01・Q01、06 U、08 H、09 M
- 根拠となるドキュメント・セクション・行番号: [Epic 02 L41–45](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L41-L45)、[Epic 02 L77–84](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L77-L84)、[Epic 03 L34–76](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L34-L76)、[Epic 03 L99–140](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L99-L140)、[Epic 06 L79–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L79-L83)、[Epic 08 L53–56](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L53-L56)、[Epic 09 L62–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L62-L68)

#### 問題

管理可能な操作を共通ジョブへ渡す方針はある。クラシックメニュー補完や、プロパティが開いた後に対象状態が変わる場合の制限と、未識別 verb の委譲範囲が曖昧。

#### 再現・発生シナリオ

検索結果の複数選択から標準補完を開き、別ペインで同じ対象を Dirty にする。補完側の削除や標準プロパティから属性変更を行う。

#### 影響

fyler が提供した入口から承認や直列化を経ずに変更できる。利用者には Shell を起動できたことと意図したファイル操作の成否が同じに見える。

#### 解決候補

fyler 内では識別できる変更を管理経路に固定し、残りを明示的な外部委譲とする。全ての項目を同じ補完メニューに残す場合は、管理外の意味を明示して許容条件を定める。

#### 推奨

既知の削除・貼り付け・rename を補完から迂回させない。委譲の時点で Dirty・オフライン・選択の世代を確認し、委譲後に生じる変更は外部結果として扱う。属性変更可能な標準 UI は起動時の境界を明示する。

#### 開発者判断

管理対象の保証を優先する入口と、外部変更を許す入口を決める。拡張の個別適合性は PoC。[D-05](07-developer-decisions.md#d-05)。

<a id="rev-007"></a>

### REV-007: フォルダ登録・Win+E・完全終了の組合せ

- Severity: High
- Resolution Phase: PoC
- Confidence: High
- 関連 Epic: 03・04・07・09
- 関連する機能 ID・意思決定 ID: 04 A–L・N–O / W03・W04・W05、03 Q / Q01、07 O、09 C / W08
- 根拠となるドキュメント・セクション・行番号: [Epic 04 L43–74](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L43-L74)、[Epic 04 L91–109](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L91-L109)、[Epic 04 L117–134](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L117-L134)、[Epic 07 L90–96](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L90-L96)、[Epic 09 L50–54](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L50-L54)、[IExecuteCommand](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-iexecutecommand) · [SHOpenFolderAndSelectItems](https://learn.microsoft.com/en-us/windows/win32/api/shlobj_core/nf-shlobj_core-shopenfolderandselectitems) · [LowLevelKeyboardProc](https://learn.microsoft.com/en-us/windows/win32/winmsg/lowlevelkeyboardproc) · [Arke の登録コード](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/crates/core/src/folder_handler.rs#L249-L324)

#### 問題

Windows の公開 API で確認できる単位は Shell verb 実行や Explorer での選択など。公開文書から Win+E と各起動元の委譲を任意のビルドで独立保証できる根拠は得られなかった。Arke の固定コミットには登録経路がある。

#### 再現・発生シナリオ

フォルダハンドラーを無効、Win+E のみ有効にし、fyler を完全終了した状態で Win+E、タスクバー、ブラウザーの親表示を試す。競合時とアンインストール後も試す。

#### 影響

一部構成は起動しない、同じ操作が二重に開く、Explorer への復元が壊れる。未対応構成の判定をリリース終盤に回すと OS 統合の設計が戻る。

#### 解決候補

登録可能な起動元を実機で確定し、フックはプロセス稼働中だけの候補とする。登録非対応は Explorer 経路または明示 CLI を残す。

#### 推奨

実機で独立設定、完全終了、復帰、既存設定の復元を組合せ検証する。Win+E だけに絞れるか、Explorer アイコンにも影響するかを個別に記録する。

#### 開発者判断

PoC の結果で設定の縮小や常駐条件が必要なら、確定仕様の変更として判断する。[P-01](04-poc-candidates.md#p-01)。

<a id="rev-008"></a>

### REV-008: 外部起動のフォールバックと遅延受理の競合

- Severity: High
- Resolution Phase: Architecture
- Confidence: High
- 関連 Epic: 04・07・08
- 関連する機能 ID・意思決定 ID: 04 P–Y / W05、07 O・P・X / N05、08 J・AA / S01・Q02
- 根拠となるドキュメント・セクション・行番号: [Epic 04 L76–96](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L76-L96)、[Epic 04 L127–134](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L127-L134)、[Epic 07 L90–98](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L90-L98)、[Epic 08 L76–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L83)

#### 問題

受付と表示完了を区別する方針だけでは、返信消失時に fyler と Explorer の両方が同じ要求を消費し得る。起動途中に遅れて完了するセッション復元が、明示要求の表示先を書き換える可能性もある。

#### 再現・発生シナリオ

コールド起動中に外部から複数選択要求が届く。受付後の応答が遅れ、依頼側は Explorer へ委譲する。直後にセッション復元と元要求が表示まで進む。

#### 影響

二重表示、別場所の選択、フォーカスの奪い合い、復旧候補の見落としにつながる。

#### 解決候補

所有権を確定する応答と表示の完了を分離する。期限または取消通知で旧要求の表示権を失効させる案と、受理確定後はフォールバックを行わない案を比較する。

#### 推奨

初期化・終了移行中も依頼単位と表示権限を明示し、二重表示が起き得る障害境界を定義する。明示要求の表示を復元結果で上書きせず、復旧は独立した入口に残す。

#### 開発者判断

設計で決められる。二重表示防止の確定要件が対象経路で成立しない場合は PoC の結果を持ち帰る。

<a id="rev-009"></a>

### REV-009: アプリ全体の直列化・undo とログオンセッション

- Severity: High
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・04・07・08
- 関連する機能 ID・意思決定 ID: 01 A–C / F05、02 N・R / F03・F04、04 M・Y / W05、07 W・Y / N05・N06、08 M–P / S02
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L27–36](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L27-L36)、[Epic 01 L64–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L64-L68)、[Epic 02 L41–45](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L41-L45)、[Epic 02 L104–108](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L104-L108)、[Epic 04 L69–74](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L69-L74)、[Epic 04 L91–96](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L91-L96)、[Epic 07 L100–102](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L100-L102)、[Epic 08 L59–66](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L59-L66)

#### 問題

管理主体はセッション単位だが、アプリ全体の操作履歴・undo・排他がユーザー全体かセッション内かは未定。同一ユーザーの設定・ワークスペースの書き込み権限もこの選択に影響される。

#### 再現・発生シナリオ

同一ユーザーのローカルとリモートの別ログオンで同じ計画対象と履歴を開き、一方が rename、もう一方が undo または取り出しを試みる。

#### 影響

二重逆操作、履歴の上書き、別セッションで使用するデバイスの誤解釈が起こる。強い権限の管理主体に通常起動が吸い込まれると権限境界にも影響する。

#### 解決候補

セッションごとに操作権威を分ける方式は個別起動と整合するが、他セッションは外部変更になる。ユーザー全体の単一書き込み権威は順序を統一できる一方、セッション間の権限・UI 委譲が難しい。

#### 推奨

セッションを操作と undo の境界とし、再起動時に適切な履歴を回収する帰属の規則を定める。同時書き込みを許す永続物は保護し、OS の使用中拒否も尊重する。

#### 開発者判断

再起動後保持の意味と複数同時ログオン間で共有する状態を選ぶ。[D-06](07-developer-decisions.md#d-06)。

<a id="rev-010"></a>

### REV-010: 検索の ACL と索引・キャッシュからの情報露出

- Severity: Critical
- Resolution Phase: Architecture
- Confidence: High
- 関連 Epic: 03・05・06・08
- 関連する機能 ID・意思決定 ID: 03 N / V07、05 U–W・Y、06 H・K–N・U・W / N02、08 E・W / S01・S03
- 根拠となるドキュメント・セクション・行番号: [Epic 03 L89–97](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L89-L97)、[Epic 05 L123–137](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/05-preview-system.md#L123-L137)、[Epic 06 L59–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L59-L68)、[Epic 06 L79–92](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L79-L92)、[Epic 06 L102–115](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L102-L115)、[Epic 08 L48–57](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L48-L57)、[Epic 08 L68–74](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L68-L74)

#### 問題

操作直前の再検証は結果の露出を防げない。メタデータ取得時から権限が変わる場合、候補名・件数・保存索引・履歴・プレビューがそれぞれ違う鮮度で残る。

#### 再現・発生シナリオ

任意サービス付きの索引構築後、共有フォルダへの閲覧権を剥奪する。古い検索結果、補完、最近の検索やプレビューキャッシュで内容を確認する。

#### 影響

ファイル名・所在・内容が権限のない文脈に表示される。メタデータだけでも機密情報になり得る。

#### 解決候補

現在の資格情報で可視性が確認できる結果だけ返す、権限文脈ごとに永続データを分ける、特権由来データの露出を抑える設計を組み合わせる。

#### 推奨

検索表示・件数・補完・キャッシュ再利用の各境界で、当該ユーザーに認可された範囲だけを返す。アクセスを検証できなければ抑止し、利用不可や不完全性を示す。

#### 開発者判断

権限外公開の禁止は確定済み。検証点と権限変更時の無効化を全体設計で決める。

<a id="rev-011"></a>

### REV-011: ごみ箱消去で承認される範囲の固定

- Severity: Critical
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・03・08・09
- 関連する機能 ID・意思決定 ID: 01 G–I / F07・F08、02 L–N・R / F02–F04、03 D、08 E–F、09 D・G・L・M / W08
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L38–52](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L38-L52)、[Epic 02 L31–45](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L31-L45)、[Epic 03 L45–58](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L45-L58)、[Epic 08 L48–57](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L48-L57)、[Epic 09 L46–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L46-L68)、[SHEmptyRecycleBinW](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shemptyrecyclebinw)

#### 問題

選択した項目を完全削除する契約はある。空にする操作の対象が承認時の項目集合か、指定範囲の実行時の全項目かが未定。表示のフィルター・未接続ドライブ・待機中の追加によって対象が変わる。

#### 再現・発生シナリオ

D: のフィルター中に消去を要求し、実行待ちの間に Explorer が別項目を削除し同じレターの媒体も入れ替わる。

#### 影響

目に見えなかった項目や別媒体の項目を取り消せない形で失う。一括 API の結果から項目別の成否を推定して誤表示するおそれもある。

#### 解決候補

承認時の項目集合に限定する方式は追跡しやすい。実行時点の全対象を許す方式は標準操作に近いが、範囲承認と追加項目の扱いが必要。

#### 推奨

項目の完全削除と範囲の消去を区別する。消去の影響範囲・フィルターとの関係・取り消し不能を一度の権威ある確認で明示し、対象集合または媒体が変化したら再承認する。

#### 開発者判断

範囲の意味と確認の位置を決める。ドライブ単位消去の採否は暫定のまま PoC で比較できる。[D-07](07-developer-decisions.md#d-07)。

<a id="rev-012"></a>

### REV-012: ごみ箱復元の個別結果と標準 UI の限界

- Severity: High
- Resolution Phase: PoC
- Confidence: High
- 関連 Epic: 01・02・03・08・09
- 関連する機能 ID・意思決定 ID: 01 A–C・H / F05・F08、02 L–M・R、03 D・O、08 E、09 H–K・O / W08
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L27–34](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L27-L34)、[Epic 02 L31–36](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L31-L36)、[Epic 03 L45–58](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L45-L58)、[Epic 08 L48–57](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L48-L57)、[Epic 09 L50–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L50-L68)、[Epic 09 L100–105](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L100-L105)、[PostMoveItem](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperationprogresssink-postmoveitem) · [GetAnyOperationsAborted](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifileoperation-getanyoperationsaborted)

#### 問題

一般の `IFileOperation` 呼出には個別の結果取得手段がある。ごみ箱の復元 verb で、衝突結果・復元された実体・退避前の内容が項目単位で取れるという根拠はない。

#### 再現・発生シナリオ

同じ元パスの複数項目を選び、元パスに現ファイルが存在する状態で標準の衝突選択・一部スキップ・途中取消を行う。

#### 影響

復元の誤帰属、結果不明な復元を完了として通過させる判断、保全できていない既存データの上書きにつながる。

#### 解決候補

標準 UI と項目結果が両立する経路、管理可能な復元経路、保全・結果照合ができない変更を利用不可とする方式を比較する。

#### 推奨

選択した Shell 項目と出力実体の因果を実機確認し、観測できない結果は不明とする。W08-O により復元自体は非 undo。通常削除のごみ箱対応可否も同じ検証で区別する。

#### 開発者判断

まず PoC。元場所への安全な複数復元を満たせない環境の対応範囲を必要に応じ判断する。[P-03](04-poc-candidates.md#p-03)。

<a id="rev-013"></a>

### REV-013: ZIP の公開と復旧記録の食い違い

- Severity: High
- Resolution Phase: Architecture
- Confidence: High
- 関連 Epic: 01・02・08・09
- 関連する機能 ID・意思決定 ID: 01 E・H–I / F05・F08、02 J–M・P / F01–F03、08 AD / Q02、09 AA–AF / F09・既存 ZIP 展開
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L27–34](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L27-L34)、[Epic 01 L45–52](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L45-L52)、[Epic 02 L24–36](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L24-L36)、[Epic 08 L76–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L83)、[Epic 09 L73–90](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L73-L90)

#### 問題

圧縮は完成 ZIP の公開が成功条件。展開は項目ごとに公開できる。公開済み成果物、旧出力の退避、ジョブ結果が食い違う場合の復旧手掛かりと最小単位は共通設計が必要。

#### 再現・発生シナリオ

圧縮出力を差し替えた直後に異常終了し、結果だけ未記録になる。別の展開では 3 項目中 2 項目を公開し、次の出力中に容量を使い切る。

#### 影響

既存出力の消失、正常な新出力の消去、展開済み項目の再実行、完了前の 100% 表示から誤った終了判断が起こり得る。

#### 解決候補

公開と記録の間を復旧できる規則を置く。保証できない媒体では公開方式を制限する。圧縮と展開で成果物の単位を変えつつ共通結果へ投影する。

#### 推奨

確定前の出力、保全済み旧出力、公開確認済み、結果不明を識別する。展開の一時出力と確定項目を区別して保持し、未知の公開を無断で再実行・削除しない。

#### 開発者判断

設計と障害注入で検証する。[P-08](04-poc-candidates.md#p-08)。

<a id="rev-014"></a>

### REV-014: ZIP 展開先の封じ込めと名前衝突

- Severity: Critical
- Resolution Phase: Architecture
- Confidence: High
- 関連 Epic: 01・02・08・09
- 関連する機能 ID・意思決定 ID: 01 G–I / F07・F08、02 N / F03、08 E・AD / S01・Q02、09 AF / 既存 ZIP 展開
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L38–52](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L38-L52)、[Epic 02 L41–45](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L41-L45)、[Epic 08 L48–57](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L48-L57)、[Epic 09 L88–90](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L88-L90)、[fyler の ZIP 検査・書き込み](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/crates/fyler-fsops/src/extract.rs#L235-L270)

#### 問題

展開先外への書き込み禁止は明示済み。既存コードのパス文字列検査だけでは、実行時の親ディレクトリの同一性、Windows 名の解決、リンク経由の実際の書き込み先の保証を検証できない。

#### 再現・発生シナリオ

展開の計画と公開の間に親ディレクトリの参照先が変わる。別の入力では、Windows 上で同じ出力名になる複数項目が含まれる。

#### 影響

展開先外への書き込みや既存データの破壊につながる。成功済み項目でも、単純なパス再利用で安全な後始末や undo ができない。

#### 解決候補

実行する書き込みと承認された出力境界を突き合わせる。一時領域での展開後に項目ごとに公開する案も、公開先で同じ保証が必要。

#### 推奨

同一性・名前解決の共通契約を展開にも適用し、境界内と確かめられない出力は拒否する。入力検査と実行中の容量・項目数上限の両方を設ける。

#### 開発者判断

禁止事項は確定済み。レパース対象と名前衝突を含む実装境界を全体設計・PoC で確認する。[P-08](04-poc-candidates.md#p-08)。

<a id="rev-015"></a>

### REV-015: 標準プレビューと Windows の信頼境界

- Severity: High
- Resolution Phase: PoC
- Confidence: High
- 関連 Epic: 03・05・06・08・09
- 関連する機能 ID・意思決定 ID: 03 O–Q / Q01、05 A・T–W / V01–V03、06 U / N02、08 AB–AC / Q02、09 N / W08
- 根拠となるドキュメント・セクション・行番号: [Epic 03 L99–122](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L99-L122)、[Epic 05 L41–45](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/05-preview-system.md#L41-L45)、[Epic 05 L110–137](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/05-preview-system.md#L110-L137)、[Epic 05 L176–192](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/05-preview-system.md#L176-L192)、[Epic 06 L79–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L79-L83)、[Epic 08 L76–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L83)、[Epic 09 L62–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L62-L68)、[Preview Handlers and Shell Preview Host](https://learn.microsoft.com/en-us/windows/win32/shell/preview-handlers) · [Microsoft の Explorer プレビュー既定動作](https://support.microsoft.com/en-us/servicing/os/windows/docs/2025/10/file-explorer-automatically-disables-the-preview-feature-for-files-downloaded-from-the-internet)

#### 問題

標準プレビューハンドラーの別プロセス動作だけで、権限・ネットワーク・ポリシーは保証できない。代替レンダリングでも共通に守る判定が必要。Explorer は対象セキュリティ更新後に MOTW や Internet Zone 共有のプレビューを既定で抑止する。

#### 再現・発生シナリオ

オンライン専用ファイル、MOTW 付き PDF、外部参照を含む文書を表示しようとする。標準経路を使えず形式別レンダリングへ切り替わる。

#### 影響

OS の信頼境界を意図せず迂回する、ネットワークに接続する、やり直しで権限外のキャッシュを表示する可能性がある。

#### 解決候補

OS 標準で必要な制約を確認できる経路に限定し、安全性・プレビュー機能に不足があれば同等のポリシーを守れる形式別経路を評価する。

#### 推奨

取得前に信頼・権限・クラウド条件を判定し、標準と代替経路に適用する。埋め込み UI・機能・隔離とセキュリティを独立に検証する。

#### 開発者判断

PoC 後に対応経路を決める。必要な機能・安全性を満たさないハンドラーは現行仕様の範囲で利用不可にできる。[P-04](04-poc-candidates.md#p-04)。

<a id="rev-016"></a>

### REV-016: Neovim の編集状態と複数の OS ウィンドウ

- Severity: High
- Resolution Phase: PoC
- Confidence: High
- 関連 Epic: 03・04・05・06・07
- 関連する機能 ID・意思決定 ID: 03 E・I / W01–W02、04 Q–S / W05、05 D–G、06 R、07 K–N・P・W / N05
- 根拠となるドキュメント・セクション・行番号: [Epic 03 L60–87](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L60-L87)、[Epic 04 L76–89](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L76-L89)、[Epic 05 L47–69](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/05-preview-system.md#L47-L69)、[Epic 06 L70–77](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L70-L77)、[Epic 07 L39–66](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L39-L66)、[Epic 07 L90–117](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L90-L117)、[Neovim API](https://neovim.io/doc/user/api/) · [fyler の Neovim 起動経路](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/crates/fyler-app/src/pane_runtime.rs#L345-L370)

#### 問題

Window/Tab/Pane と Neovim のスコープを一対一に仮定できない。共有セッションで複数 UI を接続しても画面寸法は共有され、現在のウィンドウ切替は Neovim の操作状態にも影響する。既存はペイン単位起動。

#### 再現・発生シナリオ

異なる DPI の二窓で、IME 変換または Visual Block 選択を含む Dirty タブを移動する。その間にプレビューや標準ダイアログを開閉し、元の一覧に戻る。

#### 影響

入力・承認が別ペインへ漏れる、編集中の状態を失う、分離案のプロセス増加で切替性能が低下する。

#### 解決候補

アプリ・ウィンドウ・タブ・ペイン単位の共有を比較し、移動を同一編集状態の引き継ぎで実現できるか測る。

#### 推奨

入力先、現在モード、復帰先、編集内容・カーソル・undo の寿命と障害範囲を実験で確認する。通常の切替とクラッシュ復旧で保証する状態を別にする。

#### 開発者判断

PoC で確定仕様を維持できる方式を比較する。方式で制約を解けなければ変更案を開発者に返す。[P-06](04-poc-candidates.md#p-06)。

<a id="rev-017"></a>

### REV-017: 破損・容量不足・アンインストール時の復旧資産の扱い

- Severity: Critical
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・04・06・07・08・09
- 関連する機能 ID・意思決定 ID: 01 B・E・H–I / F05・F08、04 F–I / W03、06 K / N02、07 P・Y / N05、Q03
- 根拠となるドキュメント・セクション・行番号: [Epic 01 L27–34](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L27-L34)、[Epic 01 L45–52](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/01-file-operation-reliability.md#L45-L52)、[Epic 04 L53–60](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L53-L60)、[Epic 06 L59–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L59-L68)、[Epic 07 L90–98](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L90-L98)、[Epic 09 L62–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L62-L68)、[ROADMAP L23–30](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/ROADMAP.md#L23-L30)、[現行アンインストール処理](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/installer/fyler.iss#L49-L130)

#### 問題

再生成可能な索引と、元データが唯一残る退避・未解決 journal・登録復元用情報とで必要な保全が異なる。現行 Inno Setup の既定は設定・undo データの削除で、サイレント時も明示フラグなしでは削除する。再設計後の既定の扱いが未定。

#### 再現・発生シナリオ

journal の一部が壊れ、上書き前データがバックアップだけに残った状態で更新・サイレントアンインストールする。復元用情報まで削除される場合も考える。

#### 影響

元ファイルや復旧手掛かりが消える。空の journal を初期化して書き込みを継続すると、気付かないまま未解決の対象を変更する。

#### 解決候補

復旧資産を既定保持して明示的な削除を求める。再生成可能物だけを自動初期化する。書込み記録不能時に影響する操作を止める案と、例外を限定する案を比較する。

#### 推奨

未解決復旧・登録復元情報を破損中も既定保全し、保持領域の不足時は復旧記録が必要な変更を拒否する。更新・削除・ポータブル移動の方針を共通化する。

#### 開発者判断

配布処理の既定と、記録不能時に許容する変更の立場を決める。フォーマット・容量値は設計へ委ねる。[D-08](07-developer-decisions.md#d-08)。

<a id="rev-018"></a>

### REV-018: 既存の基本操作の継承範囲

- Severity: Medium
- Resolution Phase: Specification
- Confidence: High
- 関連 Epic: 01・02・03・04・06・07・09
- 関連する機能 ID・意思決定 ID: 02 R / F04、03 J・M / W01・V07、04 A・U / W03・W05、07 B・O / N05、09 AF
- 根拠となるドキュメント・セクション・行番号: [Epic 02 L77–84](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/02-job-management.md#L77-L84)、[Epic 03 L78–97](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/03-windows-shell-integration.md#L78-L97)、[Epic 04 L43–60](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L43-L60)、[Epic 04 L85–89](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L85-L89)、[Epic 07 L43–59](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L43-L59)、[Epic 07 L90–98](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L90-L98)、[Epic 09 L88–90](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/09-file-management-utilities.md#L88-L90)、[SCOPE L3–7](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/SCOPE.md#L3-L7)、[SCOPE L81–93](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/SCOPE.md#L81-L93)、[README L11–23](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/README.md#L11-L23)、[現行 README の機能一覧](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/README.md#L5-L42)

#### 問題

明示置換は Open With、種類アイコン、2 ペイン上限など。外部アプリとの実ファイルの受け渡し、既存の追加 verb、ブックマーク、キー設定・IME などは新規採否の表から維持水準を読み取れない。

#### 再現・発生シナリオ

再設計後の 1 タブ起動で既存の登録場所を選び、Explorer から実ファイルを貼り付け、まとめて rename して外部アプリに渡す。

#### 影響

Epic ごとの納品判定が通っても日常のファイル管理・Vim ワークフローが退行し得る。仕様外の移植に全体設計が引きずられる可能性もある。

#### 解決候補

日常フローと設定・ユーザーデータ単位で維持・再設計・廃止を決める。形式に互換性を設ける場合と、再設定・移行手順を案内する場合を比較する。

#### 推奨

実ファイルのクリップボード／D&D と Vim 編集等の基準フローを明記する。明示済みの変更を反映し、その他の既存操作を機能単位で判断する。

#### 開発者判断

既存の基本操作について維持するユーザー体験と移行時の扱いを承認する。[D-09](07-developer-decisions.md#d-09)。

<a id="rev-019"></a>

### REV-019: Phase 0 に不足する横断要件の到達条件

- Severity: High
- Resolution Phase: Architecture
- Confidence: High
- 関連 Epic: 01〜09
- 関連する機能 ID・意思決定 ID: Q02・Q03・Q05、06 R、07 K–N・W、08 X–AD
- 根拠となるドキュメント・セクション・行番号: [ROADMAP L5–30](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/ROADMAP.md#L5-L30)、[SCOPE L81–89](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/SCOPE.md#L81-L89)、[Epic 06 L94–107](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L94-L107)、[Epic 07 L100–118](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L100-L118)、[Epic 08 L76–99](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L99)

#### 問題

ROADMAP は Q03・Q05 と非同期処理の調査を早期に挙げる。Q02 の設計時期は暫定で、測定点・更新期限・上限・負荷隔離の合否や、Epic 06・07・08 から先行設計へ戻す契約が明確でない。

#### 再現・発生シナリオ

Phase 1 の操作基盤が全件完了まで UI を更新せず、Phase 3 のフィルター実装で可視一覧と操作スコープを分ける必要が判明する。

#### 影響

後から状態・結果・非同期実行境界の作り直しが発生する。応答性や性能の合格を計測できない。

#### 解決候補

Phase 0 に契約・基準・小規模 PoC を置き、縦断の一件を合格させる。UI の完成順は別に管理する。

#### 推奨

Q02・Q03・Q05 を Phase 0 から全 Epic の到達条件にし、UI 操作遅延、危険操作の停止状態、破損・復旧、プロセス総資源を横断で記録する。

#### 開発者判断

ロードマップは暫定。数値目標の決定は基準計測と設計比較の段階で行える。

<a id="rev-020"></a>

### REV-020: 非表示の項目を指定して開く際の選択

- Severity: Medium
- Resolution Phase: Detailed Design
- Confidence: High
- 関連 Epic: 04・06・07・08
- 関連する機能 ID・意思決定 ID: 04 E・P–T / W03・W05、06 Q・R・V / N04、07 G・K、08 H・Z
- 根拠となるドキュメント・セクション・行番号: [Epic 04 L43–51](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L43-L51)、[Epic 04 L76–89](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L76-L89)、[Epic 06 L70–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L70-L83)、[Epic 07 L51–66](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/07-workspace-management.md#L51-L66)、[Epic 08 L48–57](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L48-L57)、[Epic 08 L76–81](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L81)

#### 問題

既存場所を再利用し指定項目を正確に選択する一方、既存フィルター・折りたたみ・非連続選択と正確な選択の優先が曖昧。Dirty やオフラインの場合は既存対象を変えられない。

#### 再現・発生シナリオ

ブラウザーの『フォルダー内に表示』が、拡張子フィルター付きの既存タブで見えない PDF を含む非連続選択を要求する。

#### 影響

表示できないのに選択済みと表示する、別項目を選ぶ、利用者のクエリを失う。一覧と検索結果で操作対象が異なる。

#### 解決候補

既存クエリを保存して一時表示する、専用の clean な表示先で開く、利用不可時は選択失敗を明示する。

#### 推奨

Dirty を変えず、要求項目だけを確実に選べる表示先を利用する。条件を退避して戻す方法と新規タブの使い分けを UI 設計で決める。

#### 開発者判断

詳細設計で解決可能。明示指定・Dirty 保護の優先順位を共有する。

<a id="rev-021"></a>

### REV-021: 通常権限の全体検索と高速化の成立条件

- Severity: High
- Resolution Phase: PoC
- Confidence: High
- 関連 Epic: 04・06・08
- 関連する機能 ID・意思決定 ID: 04 N–O / W05、06 G–N・X–Z / N02、08 E・X–AC / S01・Q02、Q05
- 根拠となるドキュメント・セクション・行番号: [Epic 04 L69–74](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/04-explorer-replacement.md#L69-L74)、[Epic 06 L59–68](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L59-L68)、[Epic 06 L86–107](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/06-search-and-filtering.md#L86-L107)、[Epic 08 L76–83](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/epics/08-storage-resilience.md#L76-L83)、[ROADMAP L23–26](https://github.com/sg004baa/fyler.windows/blob/87e03841601cd998f047f9e70f42a2868a4653a0/docs/enhancement/ROADMAP.md#L23-L26)、[FSCTL_ENUM_USN_DATA](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_enum_usn_data) · [FSCTL_READ_USN_JOURNAL](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_read_usn_journal) · [CreateFileW の直接アクセス条件](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)

#### 問題

原則として通常権限で検索できることと、通常権限の標準経路も高速であることは別の要求。USN にボリュームハンドルが必要で、直接アクセスの権限制約がある。通常列挙・再走査の実測値はない。

#### 再現・発生シナリオ

任意サービスを入れない標準ユーザーが、索引初回構築中または journal が途切れた再起動直後に複数ドライブを対象に検索する。

#### 影響

検索は使えても初回や鮮度回復の時間が日常利用に合わない可能性がある。常駐・昇格を暗黙前提にすると確定仕様と衝突する。

#### 解決候補

標準権限の段階的列挙と永続索引を評価し、条件を満たす場合だけ journal と任意サービスを追加比較する。

#### 推奨

標準経路で初回・更新・温検索を別々に計測し、範囲・鮮度・メモリ・権限検査込みの結果から速度目標を判断する。

#### 開発者判断

まず PoC。通常権限の速度目標やサービス任意の方針を見直す必要があれば、測定結果を根拠に開発者へ戻す。[P-07](04-poc-candidates.md#p-07)。
