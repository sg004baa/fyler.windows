# fyler.windows 完成度向上計画

## 目的

Windows Explorer の代替として日常的に利用できるファイルマネージャーを目指す。Arke は参考とし、fyler.windows の Neovim によるバッファ編集・操作体系を維持する。Windows のローカルファイル管理を中心に、USB・UNC/SMB も扱う。

## 確定事項（2026-12-01）

機能の採否は [SCOPE.md](SCOPE.md) を正とする。採用は将来的な開発対象への合意であり、単一リリースの約束ではない。UI は Adaptive をベースとする。次の7原則を維持する。

1. **Vim-first** — Neovim の操作体系とバッファ編集を中心とし、GUI はこれを補完する。
2. **Adaptive UI** — 機能数と常時表示する UI の情報量を比例させない。必要な場面で必要な UI を表示する。
3. **Data Safety First** — 速度・利便性よりデータ保全と操作結果の正確性を優先する。
4. **Responsive by Design** — 低速 I/O や外部コンポーネントの処理で UI が停止することを避ける。
5. **Native Where Appropriate** — Windows の機能・API を適切に活用し、既存の編集・承認・復旧モデルとの整合性を維持する。
6. **Independent Implementation** — Arke の機能仕様・設計を参考にし、異なるライセンスのソースコードを直接流用しない。依存関係のライセンスも確認する。
7. **Native UI First** — Windows 標準 UI で実現できる機能は原則として標準 UI を使用する。独自 UI の再実装を極力避け、標準 UI が不足する場合や fyler 固有の操作体系に必要な場合に限定する。見た目・テーマ統一のみを理由に独自 UI に置き換えない。標準 UI の採用でも操作体系・承認モデル・応答性との整合性を確保する。独自 UI を選ぶ際は標準 UI の検討結果と採用理由を記録する。

Native UI First の適用例（個別仕様は未確定）：コンテキストメニュー、プロパティ、Open With、ファイル/フォルダ選択、ファイルアイコン、ネットワーク認証は標準を優先。ファイルツリー、fuzzy picker、バッファ変更確認、タブ・ペインは fyler 固有 UI が候補。進捗は既存操作モデルとの整合性を検討し、標準ダイアログのためだけにエンジンを変更しない。例示は保留機能の採用を意味しない。

## 暫定計画

[ROADMAP.md](ROADMAP.md) と各 Epic は設計・実装前の検討案。採否と設計原則は確定しているが、実装方式、詳細な UI、受入条件、順序は今後の設計で確定する。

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
