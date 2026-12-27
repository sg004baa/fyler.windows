# Issue #103 Rust Operation Host

製品から独立した Windows の比較試験。同一 exe の `host` と `client` が直接ローカル Named Pipe で通信する。PowerShell は起動、障害注入、証拠収集を担当する。Job Object の試験では試験プロセスだけを対象に `KILL_ON_JOB_CLOSE` を適用する。ホストは生成した一時ディレクトリの固定ファイルだけを扱う。承認フラグは fixture の試験入力。製品で必要な編集状態・世代・承認済み計画の認証は統合試験へ引き継ぐ。未解決状態のファイルと journal は保存する。

```sh
cargo +1.100.0 xwin build --locked --release --target x86_64-pc-windows-msvc \
  --manifest-path poc/phase0/operation-host-rust/Cargo.toml
```

Windows 上の PowerShell 7 で、生成した exe を指定する。上の GUI と同じ Rust／cargo-xwin を使用した。

```powershell
poc/phase0/operation-host-rust/Test-Host.ps1 -Executable .\phase0-operation-host.exe -EvidenceDirectory .\host-evidence
```

- 受付、開始、転送用一時ファイル、実 FS 照合、終了を個別に記録。受付後にクライアントを終了し、別プロセスが実行中と完了の両方を直接照会する。Host 強制終了は一時ファイルの同期後・公開前に注入する。再起動した Host は SQLite と実 FS を照合し、未解決状態で新規変更を拒否する。
- Pipe は最大64 KiBの長さ付き JSON。読取・応答の期限が切れた場合は別クライアントで同じ要求 ID を照会する。照会時の `not_registered` だけで別の接続の処理が終わったとは判断できない。照会は書込みワーカーから独立した読み取り用の接続を使用する。
- ログオン SID の DACL とリモート接続拒否を設定する。Host はインパーソネーションでクライアントの SID・ログオン SID・AuthenticationId を検証し、クライアントはサーバー PID から同じトークン情報と同一 exe のパスを検証する。ファイルロックは1 fixture の SQLite ライターを保護する。製品のセッション単一主体、署名に基づくアイデンティティ、セッション間の資産引継ぎを実装する際には別途検証が必要。
- 実 Shell 実行は別プロセスの呼出元 HWND を照合し、COM STA で `IFileOperation` の copy/move、進捗 sink と HRESULT・aborted を取得する。試験の取消は `PreCopyItem` で注入する。取消を示すコードと変更のない実体を照合して journal に記録する。同名宛先は変更前に保留する。
- A の最小対照は同じ SQLite 状態照会をローカル Channel 越しに実行する。C は1回の接続・OS 認証・フレーム往復と、別の読取接続を含む。両方20回の生値を採る。製品構成の資源、常用負荷、冷起動、配布時の別バイナリとの差は要追試。

[追加結果](../../../docs/enhancement/architecture/poc-results/round2/README.md)・[実機手順](../../../docs/enhancement/architecture/poc-results/round2/windows.md)
