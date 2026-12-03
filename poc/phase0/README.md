# Phase 0 比較 PoC

[第2ラウンドの Windows GUI](gui-round2-gpui/README.md)・[Rust Operation Host](operation-host-rust/README.md)・[第2ラウンドの結果](../../docs/enhancement/architecture/poc-results/round2/README.md)

## 初回比較

[Issue #103](https://github.com/sg004baa/fyler.windows/issues/103) の独立実験。製品の Cargo workspace とは別に、G の二候補が `gui/Cargo.lock` と共有 fixture を使う。N は Neovim 0.12.6、M は Node.js 24.22.3 の標準ライブラリ（SQLite 3.54.1）を使い、追加パッケージは不要。

PowerShell 7 で、リポジトリのルートから実行する。

```powershell
$log = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ("fyler-evidence-" + [guid]::NewGuid()))
nvim --version
Get-FileHash (Get-Command nvim).Source
nvim --clean -i NONE --headless -l poc/phase0/neovim-sharing/compare.lua > "$log/n-smoke.jsonl"
nvim --clean -i NONE --headless -l poc/phase0/neovim-sharing/projection.lua > "$log/projection.jsonl"
poc/phase0/neovim-sharing/Measure-Resources.ps1 -Full -ResourceLog "$log/n-resources.csv" > "$log/n-full.jsonl"
node --version
node poc/phase0/operation-host/compare.mjs > "$log/m.jsonl"
```

- N の全測定は 1/10/30/50 タブ × 0/50/100% 分割をタブ／ペインで各3回。分割件数は四捨五入。短縮実行は `FYLER_PHASE0_REPEATS=1`。起動と試行の PID は JSONL、CPU 差、private/working bytes、ハンドルは CSV。共有案の `operator_switch` は期待結果ではなく必須契約の失敗を報告する負例。
- M は専用の一時ディレクトリを試行ごとに作り、後から照合できるよう保持する。ログの `fixture` はそのベース名。生存・死亡後の保有者競合、承認・Dirty・ID を共通コードで検証する。A は Worker、C は `--operation-host` と別 GUI ワーカーを使用し、親ハーネスが継承 IPC を中継する。任意の外部クライアント用の pipe は開かない。
- M の `hostLoss` は publish 後に強制終了する。journal、`owner`、`.part`、元と宛先を保全する。旧主体・外部委譲先の停止確認を省いた自動再開は実装しない。

名前付きパイプのトークン試験は、別の PowerShell で同じ Id を指定し、Probe-LogonPipe.ps1 を Server、Client の順で起動する。手順と判定は [関連試験](../../docs/enhancement/architecture/poc-results/windows-and-integration.md#関連-p-の試験)。

## GUI ビルドと比較

MSVC は VS Build Tools の C++ コンポーネント、Windows SDK（GPUI の release には fxc.exe を含む）、Rust 1.100.0 を入れた x64 開発者 PowerShell から実行する。

```powershell
cargo +1.100.0 build --locked --release --manifest-path poc/phase0/gui/Cargo.toml -p phase0-egui
cargo +1.100.0 build --locked --release --manifest-path poc/phase0/gui/Cargo.toml -p phase0-gpui
cargo +1.100.0 test --locked --manifest-path poc/phase0/gui/Cargo.toml -p phase0-grid -- --include-ignored
$fixture = poc/phase0/gui/New-Fixture.ps1 -Parent $env:TEMP -Count 100000
$fixture | ConvertTo-Json -Depth 4 > "$log/fixture.json"
$env:FYLER_PHASE0_TRANSFER_DIR = $fixture.Transfer
$env:FYLER_PHASE0_NVIM = (Get-Command nvim).Source
Get-FileHash poc/phase0/gui/Cargo.lock, poc/phase0/gui/target/release/phase0-*.exe
& poc/phase0/gui/target/release/phase0-egui.exe $fixture.List > "$log/egui.csv"
& poc/phase0/gui/target/release/phase0-gpui.exe $fixture.List > "$log/gpui.csv"
```

`New-Fixture.ps1` は各試行で新規 fixture を生成する。反復間の初期状態を揃え、必要なら同じファイル名・内容の別 fixture を用意する。生成時間、アプリ起動時の列挙、最初の grid paint、入力、flush を個別に記録する。自動試験では FYLER_PHASE0_GUI_SMOKE を 1 にすると、初回 grid から7入力を実行して閉じる。list にすると Files を開き list_visible に描画へ渡した範囲を出して閉じる。通常起動前に環境変数を解除する。paint ログは ETW の present と照合する。操作・合否・ログ提出先は [実機チェックリスト](../../docs/enhancement/architecture/poc-results/windows-and-integration.md)。

WSL の比較は Linux 側のチェックアウトと ASCII パスを使う。GNU ターゲットは MinGW、MSVC は cargo-xwin、clang-cl、lld と Windows SDK が必要。

```sh
rustup target add x86_64-pc-windows-gnu x86_64-pc-windows-msvc --toolchain 1.100.0
for candidate in phase0-egui phase0-gpui; do
  cargo +1.100.0 check --locked --target x86_64-pc-windows-gnu --manifest-path poc/phase0/gui/Cargo.toml -p "$candidate"
  cargo +1.100.0 build --locked --target x86_64-pc-windows-gnu --manifest-path poc/phase0/gui/Cargo.toml -p "$candidate"
  cargo +1.100.0 xwin build --locked --target x86_64-pc-windows-msvc --manifest-path poc/phase0/gui/Cargo.toml -p "$candidate"
done
```

両候補を同じプロファイルで比較する。GPUI 0.2.2 のデバッグ版は、実行時にビルド時の GPUI ソースパスから HLSL を読む。WSL のデバッグ実行物は Windows 側でそのパスを開けない。GPUI の release は Windows ネイティブで SDK の fxc.exe を使ってシェーダーを組み込む。必要なら GPUI_FXC_PATH を設定する。配布実行物は Windows 側で hash を照合する。GNU の check、link、起動は別々に判定する。上流依存の版、ライセンス、MSVC・GNU での観測は [比較結果](../../docs/enhancement/architecture/poc-results/observations.md) に記録する。
