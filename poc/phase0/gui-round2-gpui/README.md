# Issue #103 GUI 第2ラウンド

egui / eframe 0.35.0 は [初回の workspace と lockfile](../gui/Cargo.lock) を使用する。GPUI は Zed `0f03b8cc58d15bcf617489822fa5840832258e06` の `gpui` 0.2.2 と `gpui_windows` 0.1.0 を [専用 lockfile](Cargo.lock) で固定する。初回の crates.io 版 GPUI 0.2.2 も引き続き初回 workspace から再現できる。第2ラウンドのアプリでは上流のプラットフォーム生成・フォーカス API と終了コールバックに合わせ、初回の grid/RPC と Win32 連携を共有する。[第2ラウンド結果](../../../docs/enhancement/architecture/poc-results/round2/README.md)

## 初回または上流更新時のシェーダー生成

Windows PowerShell 7 から、リポジトリのルートで実行する。Windows SDK の x64 `fxc.exe` と対応する `d3dcompiler_47.dll` を用意する。今回は Microsoft の `Microsoft.Windows.SDK.CPP` 10.0.26100.1 の `c/bin/10.0.26100.0/x64` を使用した。SDK をインストール済みの場合はそちらのコンパイラと SDK 版を指定する。[公式 SDK パッケージ](https://www.nuget.org/packages/Microsoft.Windows.SDK.CPP/10.0.26100.1)

```powershell
$revision = '0f03b8cc58d15bcf617489822fa5840832258e06'
$shaderSource = New-Item -ItemType Directory (Join-Path $env:TEMP ("phase0-hlsl-" + [guid]::NewGuid()))
foreach ($name in 'shaders.hlsl', 'alpha_correction.hlsl') {
    curl.exe -fLsS "https://raw.githubusercontent.com/zed-industries/zed/$revision/crates/gpui_windows/src/$name" -o (Join-Path $shaderSource.FullName $name)
    if ($LASTEXITCODE -ne 0) { throw "Could not get pinned $name" }
}
$fxc = 'C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\fxc.exe'
$generated = Join-Path $shaderSource.FullName 'compiled'
poc/phase0/gui-round2-gpui/New-Shaders.ps1 -Hlsl (Join-Path $shaderSource.FullName 'shaders.hlsl') -Fxc $fxc -SdkVersion 10.0.26100.1 -OutputDirectory $generated
Get-FileHash (Join-Path $generated 'shaders_bytes.rs')
```

スクリプトは入力2ファイルの SHA-256 を照合し、上流と同じ16エントリポイント、Shader Model 4.1、`/O3` を使う。生成後は `shaders_bytes.rs` と `shaders-metadata.json` を同じ管理先に置く。WSL 上でも `sha256sum shaders_bytes.rs` を照合する。上流を更新する場合は依存 SHA、lockfile、HLSL ハッシュ、エントリポイント一覧、ライセンスを確認し、生成と両候補の再試験を行う。[上流のビルド変更](https://github.com/zed-industries/zed/pull/67693)

## WSL から release をリンク

WSL の開発環境に Rust 1.100.0、cargo-xwin 0.23.0、Clang/LLVM と xwin の Windows SDK を用意する。リポジトリのルートを作業ディレクトリとし、シェーダーは WSL から読める絶対パスを使用する。`GPUI_SHADERS_BYTES` が指すファイルの SHA-256 を先に照合する。

```sh
rustup target add x86_64-pc-windows-msvc --toolchain 1.100.0
cargo +1.100.0 xwin build --locked --release --target x86_64-pc-windows-msvc \
  --manifest-path poc/phase0/gui/Cargo.toml -p phase0-egui
GPUI_SHADERS_BYTES=/absolute/path/shaders_bytes.rs \
  cargo +1.100.0 xwin build --locked --release --target x86_64-pc-windows-msvc \
  --manifest-path poc/phase0/gui-round2-gpui/Cargo.toml
```

依存と SDK のキャッシュがあれば、`CARGO_NET_OFFLINE=true` を足して日常ビルドを WSL 内で再現できる。GPUI の Windows release は組込みバイト列を使用する。debug は実行時にコンパイル時の `CARGO_MANIFEST_DIR` 下の HLSL を開くため、WSL のパスでリンクした debug 実行物は Windows での配布対象にしない。MSVC link、Windows 起動、実機操作は個別に記録する。

Windows 用の exe 2点を Windows の試験領域へコピーし、SHA-256 を照合する。描画アダプターの依存は lockfile に固定。配布前に egui の MIT OR Apache-2.0、GPUI と Windows backend の Apache-2.0、共通フォント SIL OFL 1.1、使用する推移依存の通知を照合する。比較は展開した exe と同じ Neovim の組合せで行う。

```powershell
$nvim = (& nvim --clean --headless -i NONE -c 'lua io.stdout:write(vim.v.progpath)' -c 'qa!')
poc/phase0/gui-round2-gpui/Test-Gui.ps1 -Egui .\phase0-egui.exe -Gpui .\phase0-gpui-round2.exe -Neovim $nvim -Count 100000 -Repeats 20 -EvidenceDirectory .\gui-evidence
```

1窓の表示・非表示・最小化の CPU、メモリ、ハンドルは Windows の PowerShell 7 で採取する。

```powershell
$env:FYLER_PHASE0_NVIM = $nvim
poc/phase0/gui-round2-gpui/Measure-Idle.ps1 -Executable .\phase0-egui.exe -EvidenceDirectory .\egui-idle
poc/phase0/gui-round2-gpui/Measure-Idle.ps1 -Executable .\phase0-gpui-round2.exe -EvidenceDirectory .\gpui-idle
```

`Test-Gui.ps1` は同じ生成 fixture で処理順を交互にし、実 Neovim RPC の7入力、grid paint、一覧に渡った行と終了コードを確認する。実キー、IME、転送、異 DPI、ETW present、通常画面での操作は [追加の実機手順](../../../docs/enhancement/architecture/poc-results/round2/windows.md) に従う。
