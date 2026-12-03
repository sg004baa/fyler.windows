# fyler.windows 完成度向上計画

## 目的

Windows Explorer の代替として日常的に利用できるファイルマネージャーを目指す。Arke は参考とし、fyler.windows の Neovim によるバッファ編集・操作体系を維持する。Windows のローカルファイル管理を中心に、USB・UNC/SMB も扱う。

本計画は単なる機能追加ではなく、プロダクトのコンセプトを継承した再設計である。既存コードは再利用可能な資産であり、設計上の制約ではない。部分的・全面的な再実装も許容する。特定のリリース番号を意味しない。

## 確定事項（2026-12-01）

機能の採否は [SCOPE.md](SCOPE.md) を正とする。採用は将来的な開発対象への合意であり、単一リリースの約束ではない。UI は Adaptive をベースとする。次の9原則を採用する。

1. **Vim-first** — Neovim の操作体系とバッファ編集を中心とし、GUI はこれを補完する。
2. **Adaptive UI** — 機能数と常時表示する UI の情報量を比例させない。必要な場面で必要な UI を表示する。
3. **Data Safety First** — データ保全と操作結果の正確性を重視する。ただし既存の安全性担保方式を絶対視せず、Windows Explorer・Arke を参考に要件、リスク、利便性、性能を再評価する。
4. **Responsive by Design** — 低速 I/O や外部コンポーネントの処理で UI が停止することを避ける。
5. **Native Where Appropriate** — Windows の機能・API を適切に活用し、プロダクトとして必要な編集・承認・復旧の体験と整合させる。既存モデル自体も再評価の対象とする。
6. **Independent Implementation** — Arke の機能仕様・設計を参考にし、異なるライセンスのソースコードを直接流用しない。依存関係のライセンスも確認する。
7. **Native UI First** — Windows 標準 UI で実現できる機能は原則として標準 UI を使用する。独自 UI の再実装を極力避け、標準 UI が不足する場合や fyler 固有の操作体系に必要な場合に限定する。見た目・テーマ統一のみを理由に独自 UI に置き換えない。標準 UI の採用でも必要な操作体系・承認仕様・応答性との整合性を確保する。独自 UI を選ぶ際は標準 UI の検討結果と採用理由を記録する。
8. **Reference Implementation First** — 仕様・技術設計に迷う場合は、まずプロダクトの基幹コンセプトを確認し、Windows Explorer の標準的な挙動、Arke の機能・設計・実装を参照する。次に既存 fyler.windows の再利用案と新規設計案を比較し、品質・開発コスト・保守性に基づいて選ぶ。この順序は参照順であり、採用方式の固定順位ではない。Explorer と Arke が異なる場合は一般的な Windows の操作体験では Explorer を基本とし、Explorer にない機能・代替ファイルマネージャー固有の課題では Arke を参考にする。参照できない挙動や独自仕様の選択理由を記録する。実装の直接流用は Independent Implementation に従う。
9. **Preserve Identity, Not Implementation** — Neovim、Vim-first、バッファ編集、Adaptive UI、Native UI First というプロダクトの核を継承する。既存アーキテクチャ、クレート構成、操作エンジン、内部データモデル、承認・検証・undo・復旧の方式、安全性の担保方法を再評価し、必要なら置き換える。日常の基本ワークフロー、日本語 IME の操作体験、カスタマイズ性を継承する。旧版との後方互換性・移行は要求しない。ユーザーデータと復旧資産の保全には D-08 を適用する。既存コードへの最小差分を目的とせず、再実装自体も目的化しない。確定した機能仕様を変更する場合は開発者判断を求める。 [D-08](review/07-developer-decisions.md#d-08) [D-09](review/07-developer-decisions.md#d-09)

Native UI First の適用例：プロパティ、Open With、ファイルアイコンは Epic 03 で Windows 標準を採用することを確定。コンテキストメニューは Shell 由来の項目と fyler 固有項目を統合するため、独自の表示 UI を採用する（Native UI First の理由付き例外）。ファイル/フォルダ選択、ネットワーク認証は標準を優先する候補。ファイルツリー、fuzzy picker、バッファ変更確認、タブ・ペインは fyler 固有 UI が候補。進捗は標準 UI・操作エンジンの組み合わせを比較し、既存エンジンの維持を前提とせず、総合的に適切な方式を選ぶ。例示は保留機能の採用を意味しない。

## 暫定計画

[ROADMAP.md](ROADMAP.md) は暫定計画。採否と設計原則、および Epic 01・02 の機能仕様19項目、Epic 03 の機能仕様18項目、Epic 05 の機能仕様25項目（サイドペイン・ポップアップ両対応を含む）、Epic 07 の機能仕様25項目、Epic 04 の機能仕様25項目、Epic 06 の機能仕様26項目（コマンド別 UI・クエリ構文のみを含む）、Epic 08 の機能仕様30項目、Epic 09 の機能仕様32項目は確定済み（全9 Epic・計200項目）。各 Epic 内の確定事項・暫定詳細・未決事項を区別する。横断レビューで D-01〜D-09 を確定し、各 Epic・共通契約・受入条件に反映した。Phase 0 は Neovim のペイン単位を採用し、GUI と Operation Host を追加検証する。[方式判断と結果](architecture/README.md) 実装方式、詳細 UI、評価の数値目標、リリース順は設計・測定で決める。古い Epic の既存実装に関する記述は再利用候補であり、本 README の再設計原則を優先する。 [横断レビュー](review/README.md) [共通契約](review/02-cross-cutting-contracts.md) [横断受入条件](review/05-acceptance-test-gaps.md) [既存ワークフロー](review/08-existing-workflows.md)

- [Epic 01: File Operation Reliability](epics/01-file-operation-reliability.md)
- [Epic 02: Job Management](epics/02-job-management.md)
- [Epic 03: Windows Shell Integration](epics/03-windows-shell-integration.md)
- [Epic 04: Explorer Replacement](epics/04-explorer-replacement.md)
- [Epic 05: Preview System](epics/05-preview-system.md)
- [Epic 06: Search & Filtering](epics/06-search-and-filtering.md)
- [Epic 07: Workspace Management](epics/07-workspace-management.md)
- [Epic 08: Storage Resilience](epics/08-storage-resilience.md)
- [Epic 09: File Management Utilities](epics/09-file-management-utilities.md)

調査根拠：[Arke 調査](../research/arke/README.md)、[ギャップ分析](../research/arke/08-gap-analysis.md)、[改善候補](../research/arke/09-improvement-candidates.md)、[ライセンス](../research/arke/10-license.md)。調査はソース比較であり、Windows 実機や性能の検証は未実施。現行コードの再確認が必要。
