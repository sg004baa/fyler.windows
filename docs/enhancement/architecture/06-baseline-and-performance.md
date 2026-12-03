# 基準計測と資源予算（Q02・Q03・Q05）

## 取得状況

Windows build 26300、Ryzen 7 5825U。現行 Scoop 配布 v0.2.1 同梱 Neovim v0.12.4 の headless 起動から終了までを PowerShell の Stopwatch で計測した。SHA-256 は C969282BBBB92A5F3001499D1037887B6EB38B6D7269DF9D04113884E294E14C。引数は `--clean --headless -i NONE -c 'qa!'`。初回 327 ms、続く10回は 131, 132, 132, 145, 129, 131, 136, 136, 127, 130 ms（中央値 131.5 ms）。初回の OS キャッシュ状態は不明。これは子プロセス往復の参考値で、RPC 接続・描画・ファイル列挙を含まない。

指定コミット 87e0384 の release 実行物は checkout 内に見つからず、インストール済み版とは Cargo.lock が異なる。fyler 本体の冷温起動、操作可能フレーム、巨大一覧、低速 I/O、競合、CPU・メモリ・ハンドルは未測定。製品の基準値と閾値は、次の Windows 対話試験を両候補の前に実施して決める。

## 再現手順

G は列挙・可視行レイアウト・paint・present・入力から実表示、N は子起動・RPC・初編集、M は ready・受付・実停止・結果の永続化を分ける。追加比較は WSL cargo-xwin の release MSVC link と実 Windows 起動を先に確認する。G の表示・非表示・最小化を各60秒、窓1/2/5で WPR/ETW と資源採取を行い、present・VSync・wake・GPU を照合する。Rust の IPC と内部通信対照は応答・操作・資源を同条件で計測する。[初回計測](poc-results/README.md)・[追加検証](poc-results/round2/README.md)

1. 専用 Windows アカウントに Rust、MSVC と SDK、指定版 Neovim を用意する。下記をリポジトリのルートで実行。計測物は OneDrive の外の専用ローカル領域へ置く。OS build、CPU/RAM/GPU・ドライバ、媒体/FS・SMB 条件、モニター DPI/Hz、IME、電源モード、ウイルス対策、Git SHA・lockfile・実行物ハッシュを結果に添える。
2. 同じ名前・深さ・サイズ・件数の fixture を全候補に使う。小規模は 100 件、巨大一覧は単一ディレクトリ 10 万件、索引は階層化した 10万／100万／500万件。連番の空ファイル、別の固定サイズ転送ファイル、日本語名、深い枝を混ぜて manifest に記録。冷・温の索引は別プロファイル。初期生成時間を除外する。
3. 冷起動は OS 再起動後の初回を条件ごとに5回、温起動は同じ fixture を通常終了後に再度開き20回。常駐主体への転送・最小化からの復帰は別列にする。各回の原値と中央値、温試行の p95（nearest rank）、最大値を残す。未取得は空欄と理由を記録する。
4. ETW/WPR と入力・画面を同時収録し、起動要求、最初の表示、キーで選択が動くフレーム、完全列挙を別々に時刻化。Windows Performance Analyzer で対象 PID と子 PID を紐付ける。既存版でアプリ内イベントを採れない場合は時刻付き画面収録で計り、撮影フレーム間隔を誤差に含める。GUI 候補は input/redraw/flush/present に共通の要求 ID を付ける。

```powershell
# 新規の計測用チェックアウトとデータ領域を使う
$bench = Join-Path $env:LOCALAPPDATA ("fyler-bench-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $bench | Out-Null
git worktree add --detach "$bench/src" 87e03841601cd998f047f9e70f42a2868a4653a0
cargo build --release --locked --manifest-path "$bench/src/Cargo.toml" -p fyler-app
$exe = Join-Path $bench 'src/target/release/fyler.exe'
Get-FileHash $exe
$env:FYLER_CONFIG_DIR = Join-Path $bench 'config'
$env:XDG_STATE_HOME = Join-Path $bench 'state'
$fixture = New-Item -ItemType Directory -Path "$bench/small"
1..100 | ForEach-Object { [IO.File]::WriteAllText((Join-Path $fixture.FullName "$_.txt"), 'x') }
# WPR 利用可能な計測用端末で、他の収録がないことを確認して開始
wpr -start GeneralProfile -filemode
$p = Start-Process -FilePath $exe -ArgumentList ('"' + $fixture.FullName + '"') -PassThru
1..30 | ForEach-Object {
    $p.Refresh()
    [pscustomobject]@{ utc=[datetime]::UtcNow; pid=$p.Id; cpu_s=$p.TotalProcessorTime.TotalSeconds
        working_bytes=$p.WorkingSet64; private_bytes=$p.PrivateMemorySize64; handles=$p.HandleCount }
    Start-Sleep -Seconds 1
} | Export-Csv "$bench/resources.csv" -NoTypeInformation
wpr -stop "$bench/run.etl"
```

上は初回の小規模 fixture と親プロセス採取の例。各試行で出力名を変え、子プロセスも同じ間隔で採る。WPR の権限は収録側だけに付与し、fyler は通常ユーザーで起動する。Neovim を PATH または配布と同じ配置で解決できることを事前確認する。WSL では MinGW リンカーとターゲットを用意し、各候補で cargo build --locked --target x86_64-pc-windows-gnu を実施。生成物の Windows 実行を別記し、WSL 内の時間は実機値に混ぜない。

| 試験 | 比較する負荷と測定点 | 判定に使う観測 |
| --- | --- | --- |
| Q05 描画・入力 | 小規模／巨大一覧のスクロール、IME 入力、Filter、タブ移動。単独→索引＋プレビュー巡回＋ZIP 中 | 入力→操作可能フレーム、初回／全件、長いフレームの回数、CPU 時間と peak private bytes |
| Q02 遅延・切断 | 読取・転送中に試験 SMB の遅延／切断、USB のオフライン化。独立ローカル窓で同じ操作 | 取消要求→実停止→結果記録、待機長・停止不能枠、別窓の p95。停止不明は欠測でなく状態として記録 |
| Q05 定常資源 | アイドル60秒、窓・タブ・Host を繰り返し開閉して再びアイドル。子を含め各30サイクル | CPU、working/private bytes、ハンドル、GPU、子の残存数、戻らない増分とピーク。索引・退避のディスク量も測る |
| Q03 縮退 | 破損した設定／索引／journal を一種類ずつ配置し、容量を制限した VHD で同じ保存を試す | 起動可否、復旧入口までの時間、元資産のハッシュ、変更開始の有無。再生成・保全対象が混ざれば失敗 |

予算は基準の分布と機器差を見て開発者が承認する。対話の p95・資源ピーク・待機上限・媒体別同時数・解決済み退避の件数／容量を候補ごとに記録する。超過時は検索投入の抑制、非表示プレビュー破棄、Clean タブ休止の順で比較。安全性の合否（誤変更・漏えい・二重適用ゼロ）は速度と交換しない。
