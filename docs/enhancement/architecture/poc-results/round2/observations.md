# 第2ラウンドの実行結果

Windows 11 Home 26300、Ryzen 7 5825U、RAM 16,475,271,168 bytes、AMD Radeon (TM) Graphics 31.0.21925.1001。GPU の報告値は1920×1080、75 Hz。電源はバランス。CorvusSKK 3.3.1 のインストールと2画面を確認。今回の自動試験には IME 操作・DPI 切替を含めていない。Windows 側の exe は WSL 2 Ubuntu 24.04.5 LTS、Rust 1.100.0、cargo-xwin 0.23.0 でリンクした。試験はローカルの Windows 一時領域に生成した fixture を使用。AV の条件と OS キャッシュの初期状態は未採取。[Windows 構成](evidence/windows-environment.json)・[GUI 実行条件と exe、Neovim のハッシュ](evidence/gui-environment.json)

## AD-01 の release 経路

| 手順 | 結果 |
| --- | --- |
| egui 0.35.0 | WSL cargo-xwin → MSVC release → Windows 上の Neovim 描画・一覧・正常終了 |
| 更新版 GPUI | Zed `0f03b8cc58d15bcf617489822fa5840832258e06` の `gpui` 0.2.2 と `gpui_windows` 0.1.0。Windows SDK の fxc で同 SHA の HLSL と include から生成 → WSL で `GPUI_SHADERS_BYTES` を指定して MSVC release → Windows 上の Neovim 描画・一覧・正常終了 |
| 日常ビルド | キャッシュと生成物を再利用し、`CARGO_NET_OFFLINE=true` の WSL release 再実行を確認。Windows 側のシェーダー再生成は不要 |
| 共通 RPC | WSL で MSVC のテスト exe をリンクし、Windows で `--include-ignored`。符号付き scroll を含む描画更新と、実 Neovim RPC・編集・入力の2試験が成功 |

生成には Microsoft Windows SDK CPP 10.0.26100.1 の fxc を使用し、16個のシェーダーを確認した。初回の生成試行は `alpha_correction.hlsl` がなく X1507 で停止し、同 SHA の include を配置して解消。初回のリンク試行ではアプリ側の `/MANIFESTINPUT` が mt.exe を要求した。llvm-rc での追加埋込みでも上流と同じ ID の重複を検出した。上流 GPUI の `windows-manifest` 機能で埋込み済みと確認し、アプリ側の追加処理を外してリンク・起動した。debug は依然として実行時にビルド時パスの HLSL を読む。[生成メタデータ](evidence/shaders-metadata.json)・[共通 RPC テスト](evidence/grid-tests.txt)・[更新版 GPUI の再現手順](../../../../../poc/phase0/gui-round2-gpui/README.md)

| lockfile | SHA-256 |
| --- | --- |
| 初回から使用する GUI workspace | `EDC9DEF94D2842C8C8FF5B40A6748F8BE0BF24EF1A38E29CA739C6189F9977CE` |
| 更新版 GPUI | `68453EB3150AAF0EE0C87D4253F5E3992553C59DE813265CFE3FF70351D08F16` |
| Rust Operation Host | `79D5906994907CBE40B9F497E68AC7B14160ACB8F60FDF215EAB538EE697B2E9` |

> ハッシュは検証時の作業コピーのバイト列。Git の改行変換を適用した checkout では、論理内容の照合に lockfile の Git blob または LF へ正規化した値を用いる。

## GUI の起動、一覧と上流差分

同じ生成済み10万件と Neovim 0.12.6、アプリ既定の720×480論理ピクセルを使い、候補順を交互にして grid/list を各20回起動した。初回の温度・キャッシュ状態は不明。反復の一部は別 PoC のビルド／試験と重なった。中央値／nearest-rank p95／最大（ms）は下表。GPUI の一覧は高さ測定だけの最初の callback を除いた。コピー元と比較条件は [40組の起動結果](evidence/gui-runs.csv)・[イベントログ](evidence/gui-events.csv)・[集計](evidence/gui-summary.csv) に記録。

| 観測点 | egui | GPUI |
| --- | ---: | ---: |
| 100,000件の列挙（list 試行） | 60.95／119.48／708.15 | 62.85／97.14／1136.11 |
| 可視行 callback 到達 | 310.82／423.14／3008.37 | 184.89／219.53／2608.26 |
| 初回 grid paint callback | 443.19／530.35／1403.98 | 477.65／496.31／1593.87 |
| 一覧 callback へ渡した行数 | 22 | 21 |

両候補とも初回よりビルド・実行経路が前進した。callback はアプリ内の観測点で、実 present・操作可能時間・入力応答を測れていない。列挙や画面更新とキャッシュ待ちの影響があり、これらの値から移行メリットは確定できない。冷5回と ETW、異 DPI、入力・転送の必須要件は [実機手順](windows.md) に残す。

| Arke の分類 | 固定 GPUI の静的照合と次の条件 |
| --- | --- |
| Idle VSync | `vsync.rs` の DwmFlush と待機経路を確認。Arke の per-window frame gate の一式は確認できていない。WPR で wake/present を追う |
| GPU テクスチャと初期化 | `directx_renderer.rs` にパス用テクスチャの確保処理、`platform.rs` に DirectX デバイス生成がある。Arke の遅延確保・事前並列初期化の移植と効果は未確認 |
| popup | Windows バックエンドは `WindowKind::AnchoredPopup` を拒否。PoC は枠内のメニューを使用。枠外の標準要件が必要なら独立 Win32 窓とフォーカスを試す |
| OLE | GPUI と winit は受信側で COPY を提示する。GPUI の `Drop` が COPY を設定する経路で、アプリの転送結果を Windows へ同期的に反映できるかが未確認。実ファイル MOVE は標準イベントに任せず、独立 Win32 層で効果と実体の整合を試す |
| focus/capture | 上流 `WM_MOUSEACTIVATE` は MA_ACTIVATE。SetCapture/ReleaseCapture を確認。Arke の非活性押下と capture loss の補完は上流で同じ保証を確認できていない。複数窓・OLE と併せて実測する |

[Arke のパッチ目録](https://github.com/Koimsurai/Arke/blob/8409e9567846860eb143341475ddbcae424f4e23/third_party/README.md)・[固定 GPUI Windows backend](https://github.com/zed-industries/zed/tree/0f03b8cc58d15bcf617489822fa5840832258e06/crates/gpui_windows/src)・[winit 0.30.13 の drop handler](https://docs.rs/crate/winit/0.30.13/source/src/platform_impl/windows/drop_handler.rs)

## 1窓のアイドル試験

候補ごとに通常状態で1窓を起動し、表示・非表示・最小化を Win32 で確認して各60秒を1回採取した。両候補の採取は並行。画面の前面・遮蔽条件、GPU メモリと wake/present は未計測。

| 状態 | egui private bytes／CPU ms | GPUI private bytes／CPU ms |
| --- | ---: | ---: |
| 表示 | 327,303,168／0 | 39,170,048／109.375 |
| 非表示 | 327,237,632／0 | 39,137,280／0 |
| 最小化 | 327,168,000／0 | 39,100,416／78.125 |

この実行物と機材では GPUI の private bytes が約8分の1。CPU の 0 はカウンタ分解能内。wgpu／DirectX やフォントなどの構成差、2/5窓の増分、ETW の wake/present、GPU メモリを追加確認して移行判断に使う。[egui 生値](evidence/egui-idle.csv)・[GPUI 生値](evidence/gpui-idle.csv)

## AD-03 の Rust/Windows 試験

受理し始める前の不完全／上限超過フレーム、匿名トークン、無承認の依頼を拒否し、journal と実体を照合した。操作中に `KILL_ON_JOB_CLOSE` でクライアントだけを終了し、独立した Host が転送を完了した。代替クライアントは直接 IPC で `started` と `completed` の両方を照会した。対照試験では同じ Job に Host を入れると、Job の終了で Host も消失し、pipe への再接続は失敗した。Host は GUI の寿命管理から独立起動する構成を候補とする。

Host を転送用一時ファイル同期後・公開前に終了した試験では、再起動した Host 自身が SQLite・元・宛先・一時ファイルを照合し `unresolved` と判定。新規変更を拒否し、元と一時ファイルを保全した。別 fixture では破損 SQLite があると起動を拒否し、元と journal のハッシュが一致した。同 ID／同計画の応答再取得、同 ID／別計画の拒否も確認した。[試験結果](evidence/host-checks.txt)・[正規化済み生ログ](evidence/host-events.jsonl)・[Host exe SHA-256](evidence/host-exe.sha256)

別プロセスの HWND を検証して実 `IFileOperation` copy/move と sink 取消を実行した。取消時は `PerformOperations` と個別結果が `0x800704C7`、`GetAnyOperationsAborted` が false。明示的な取消コードと元・宛先・一時ファイルを照合した。move の個別結果は成功コード `0x270008` で、宛先のハッシュと元の消失が一致した。標準の衝突ダイアログ、操作中の所有 HWND 消失、別ログオン・別ユーザー・昇格、Shell 委譲先の停止確認と実 Undo 資産の保全は実機・統合試験へ引き継ぐ。

小さな読み取り対照では、同一プロセス A の Channel と同一 SQLite を20回、別プロセス C の接続・双方向認証・フレーミング・追加読取接続を含む状態照会を20回測った。状態照会の中央値は A 96 µs、C 656 µs。C の1回の ready は約32.4 ms、試行後は private bytes 2,834,432、working set 10,825,728、156ハンドル、累積 CPU 15.625 ms。操作の受付後から結果記録までは Shell copy 約0.1秒、move 約0.1秒の単発観測。冷温起動分布、実操作負荷、製品相当の GUI 資源とビルド配布の別バイナリ比較は残る。[A の生値](evidence/host-timing-a.out)・[C の生値](evidence/host-timing-c.out)・[資源サンプル](evidence/host-host-sample.json)
