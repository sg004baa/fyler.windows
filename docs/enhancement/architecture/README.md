# Phase 0　全体アーキテクチャ案

[Issue #102](https://github.com/sg004baa/fyler.windows/issues/102) の開発者レビュー用。現時点の推奨は **egui を薄い表示層として残し、タブ単位の Neovim と、全窓共通の操作・復旧基盤を組み合わせる部分再実装**。GUI は安価に既存の Vim 入力を比較できる出発点であり、採用は実ファイル連携・IME・応答性の実測を条件とする。決定済みなのは [スコープ](../SCOPE.md) と [D-01〜D-09](../review/07-developer-decisions.md)。本案は方式の採択や Phase 0 の完了を示さない。

| 読みたい事項 | 設計と検証の入口 |
| --- | --- |
| A-03・A-04　何を編集し、どの窓が入力を受けるか | [GUI・Neovim・射影](01-gui-and-neovim.md) |
| A-01・A-02　何を変更し、何が終わったといえるか | [操作エンジン](02-operation-engine.md) |
| A-06　異常終了後に何を信頼できるか | [永続化・復旧](03-persistence-and-recovery.md) |
| A-05・A-07・A-08・A-09　所有者、非同期処理、Windows 境界 | [全体構成とシーケンス](04-system-architecture.md) |
| 候補を落とせる最小の実験 | [優先 PoC 計画](05-poc-plan.md) |
| A-10　基準値、劣化、資源枯渇の判定 | [計測手順](06-baseline-and-performance.md) |
| 採用条件、代替と開発者判断 | [判断表](07-architecture-decisions.md) |

調査は静的。仕様は [169ce330](https://github.com/sg004baa/fyler.windows/tree/169ce33094fb444807190c6f9def2c312060d2bc/docs/enhancement)、現行コードは [87e0384](https://github.com/sg004baa/fyler.windows/tree/87e03841601cd998f047f9e70f42a2868a4653a0/crates)、Arke は [8409e956](https://github.com/Koimsurai/Arke/tree/8409e9567846860eb143341475ddbcae424f4e23) に固定した。Explorer の標準操作と公式 API、[Arke 調査](../../research/arke/README.md)、現行コード、新規方式の順に照合した。Arke のコードは取り込まない。Windows 上のソース・配布物確認と、Windows 実機での動作計測は区別する。WSL ビルド・実機 PoC は未実施。

設計入力は [開発原則](../README.md)、[全9 Epic の工程](../ROADMAP.md)、[横断契約](../review/02-cross-cutting-contracts.md)、[設計論点](../review/03-architecture-questions.md)、[PoC 候補](../review/04-poc-candidates.md)、[横断受入](../review/05-acceptance-test-gaps.md)、[レビュー指摘](../review/01-findings.md)、[基本操作の棚卸し](../review/08-existing-workflows.md)。各文書の ID はこれらの受入条件に対応する。
