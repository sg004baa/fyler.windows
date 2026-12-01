# Epic 03: Windows Shell Integration

状態：採用機能は確定。以下の詳細は設計前の暫定案。

## 対象（確定）

- W01: OS標準コンテキストメニュー
- W02: OS標準プロパティ
- V07: Windows標準ファイルアイコン
- Q01: Shell拡張のプロセス分離

## 目的

Windows 標準メニュー・プロパティ・アイコンを利用し、外部 Shell 拡張の異常を隔離する。

## 設計方針案

標準 UI を優先する。COM apartment、HWND、メッセージ処理、所有権、IPC、タイムアウトと子プロセス終了を調査する。Shell verb による外部変更は再照合し、未保存編集を保護する。

## 未確定事項

IContextMenu 系の対応範囲、ホスト境界、アイコンのキャッシュ・非同期取得、Windows 11 のメニュー互換性。

## 依存・調整

既存の Windows 統合を調査。

## 受入条件案

実機で標準 UI、複数選択、長いパス、拡張のハング・クラッシュ時の本体応答性を検証。

## 参照

- [開発原則](../README.md)
- [開発スコープ](../SCOPE.md)
- [ロードマップ](../ROADMAP.md)
- [Arke 改善候補](../../research/arke/09-improvement-candidates.md)
