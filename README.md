# fyler for windows

fyler.windows は、[fyler.nvim](https://github.com/FylerOrg/fyler.nvim) にインスパイアされたWindows 用のスタンドアロン GUI ファイラーです。ツリー表示されたファイルシステムを Neovim のバッファのように編集することができます。

## 主な機能

- バッファを編集して rename / move / copy / delete / create をまとめて実行
- 実行前の操作内容・上書き・外部変更の確認と、直前の操作の undo
- タブごとに 2 pane（現在の合計上限は 4 pane）の分割表示と同一タブ内の move / copy
- 大規模ツリーにも対応した fuzzy finder と、ディレクトリ移動・折りたたみ・自然順ソート
- Git status、ファイル情報、OneDrive プレースホルダー、隠しファイルの表示
- ブックマークと最近使ったルート
- キーマップと leader key のカスタマイズ
- Insert / Replace / コマンドラインでの日本語 IME 入力。未確定文字列と変換候補をカーソル位置に表示
- `:terminal` による現在位置での外部ターミナル起動

## インストール

### Scoop

```pwsh
scoop bucket add sg004baa https://github.com/sg004baa/scoop-bucket
scoop install sg004baa/fyler
```

Scoop 版は portable zip をそのまま展開したものです(Neovim 同梱)。`scoop uninstall fyler` ではユーザーデータ(`%APPDATA%\fyler`, `%LOCALAPPDATA%\fyler`)は削除されません。Explorer 連携を有効にした場合は削除前に `fyler.exe --restore-explorer` を実行してください。

### installer / portable

[GitHub Releases](https://github.com/sg004baa/fyler.windows/releases) から、installer の `fyler-vX.Y.Z-windows-x64-setup.exe`、または portable zip をダウンロードしてください。

Windows の「インストールされているアプリ」からアンインストールできます。このブランチのインストーラーは対話・サイレントを問わず、設定、ワークスペース、Undo、未保存の編集、復旧記録（`%APPDATA%\fyler`、`%LOCALAPPDATA%\fyler` など）を残します。Explorer 連携の復元に失敗した場合はアプリも残るため、以下の手順で競合を確認し、復元後に再試行してください。

旧版のアンインストーラーでは既定でデータが削除されることがあります。旧版の削除時は `/KEEPDATA` を指定してください。復旧が終わるまでデータフォルダーは削除しないでください。

### Explorer 連携

通常権限の GPUI で `:FylerExplorer` を実行すると、現在のユーザーの登録状態を確認できます。開くだけでは変更しません。`Ctrl+E` で登録、`Ctrl+R` で元に戻す操作を選び、内容を確認して `Ctrl+Y` で実行します。`Esc` でキャンセル、`F5` で状態を再確認します。Windows の既定のフォルダーハンドラーや Win+E を変更する機能ではありません。

インストーラーの「Open in fyler」タスク、または `fyler.exe --register-explorer` で、現在のユーザーのフォルダー、フォルダー背景、ドライブのコンテキストメニューに「Open in fyler」を追加します。Windows 11 では「その他のオプションを表示」の中に出ることがあります。この登録の対象はパスを持つ項目で、既定の起動先と Win+E は従来の設定を使います。

`fyler.exe --restore-explorer` は登録前の値を復元し、登録後に他のアプリが変更した値を保持します。復元できない場合は `%LOCALAPPDATA%\fyler\explorer-integration` に復元記録とエラーを保持します。`fyler.exe --explorer-status` は状態を標準出力に返します。

開いていた UNC 共有やネットワークドライブが切断されると、直前の一覧を保持して自動で再試行します。Windows が資格情報を要求した場合は、対象ペインで更新を実行すると Windows のサインイン画面を開けます。再接続後は元のフォルダーの同一性を照合します。

媒体をまたぐ通常ファイルのコピー・移動・上書きは、Windows が元ファイルと両方の親フォルダーをハンドルで検証できる場合に行えます。移動前の元ファイルと上書き前の旧宛先は、同じ媒体上に Undo 用として保持します。中断時は復旧画面に操作の確定状況と一時ファイルの場所が表示されます。媒体をまたぐフォルダー転送と複数のデータストリームを持つファイルは、同じ方法で保全できることを確認できるまで保留します。

## 起動

- スタートメニューから `fyler` を起動
- コマンドラインから `fyler.exe [パス...]` を実行。場所ごとにタブを開き、ファイルは親フォルダー内で選択します。離れたファイルは Visual 範囲にせず、指定行だけを強調します。そのまま `Ctrl+C` / `Ctrl+X` または `gc` / `gm` を使うと、その集合だけが対象です。Esc、別の行への移動や編集で解除します。パス指定起動で保存済みセッションは置き換えません。
- installer で任意の Explorer コンテキストメニュー統合を選び、ディレクトリから起動

通常権限・同じユーザーのログオンセッション・同じ設定先では、起動済みのウィンドウに要求を渡します。引数なしならアクティブ化、パス指定なら同じ場所の編集していないペインを優先します。編集中のペインや隠しファイルを表示できないペインは変更せず、別タブに開きます。上限を超えた場合は未表示の場所を通知します。受付応答が届かなくても重複実行を避けるため自動再送しません。

## タブとキーマップ

通常モードで `Ctrl+T` を押すと現在の場所を新しいタブで開きます。`gt` / `gT` または上部のタブで切り替え、`<leader>H` / `<leader>L` で並び替え、`<leader>q` でタブを閉じます。未保存のあるタブには ● が付き、切り替えても編集内容は残ります。編集中のタブを閉じる前には保存または編集の取り消しが必要です。

`?` で現在のキー設定を表示します。文字を入力して絞り込み、Esc で戻れます。キーマップの設定名は `tab_new`、`tab_next`、`tab_previous`、`tab_move_left`、`tab_move_right`、`tab_close` です。

- `<leader>e` でブックマーク、ドライブ、最近開いた場所を検索し、Enter で移動します。Git 管理下ではブランチと作業ツリーの変更種別をバッファの外に表示します。
- `<leader>w` または `:FylerMoveWindow` でタブを別ウィンドウへ移します。2 窓の一方を閉じると、編集内容を保ったままタブを合流します。合流後、構成を変えずに終了すると、セッション復元時は元の 2 窓に戻ります。2 窓のまま保存した名前付き構成も、開くときにタブを振り分けます。保存先モニターがなくなった場合はメイン画面に収めます。
- フォルダー行で `:FylerTab open`（新しいタブ）、`background`（背面）、`window`（別窓）、`split`（上下）、`vsplit`（左右）。`:FylerTab ratio 60` で上または左を 60% に調整し、`:FylerTab goto 2` で 2 番目に移ります。
- `:FylerTab name 名前` で名前を付け、`:FylerTab pin` で固定を切り替えます。`duplicate` は場所の複製、`reopen` は閉じたタブの復元、`only` / `right` は他のタブ / 右側のタブの整理です。
- `:FylerWorkspace save 名前` で現在の構成を保存。`:FylerWorkspace` で一覧を絞り込み、Enter で固定以外を置換、Shift+Enter で追加、Ctrl+Enter で別ウィンドウに開きます。未保存の編集は名前付きの構成には含みません。置換できないときは元の編集を残します。
- 未保存の編集があるタブを閉じる、または構成を置き換えるときは対象を一覧します。`Ctrl+S` で対象だけを順番に保存確認、`Ctrl+D` の後に `Ctrl+Y` で表示された編集とその復旧コピーを破棄、`Esc` で中止します。保存が途中で中止・失敗した場合は置換を行わず、保存完了を確認できたタブだけを閉じます。未処理・再編集・固定されたタブと、片側に未保存の編集がある分割タブは残します。
- `:FylerWorkspace rename 旧名 -> 新名`、`copy 旧名 -> 新名`、`up 名前`、`down 名前` で整理。保存済みの構成を上書きする場合は `:FylerWorkspace! save 名前`、構成だけを削除する場合は `:FylerWorkspace! delete 名前` と明示します。

既定は1タブ・1ペインです。`config.toml` で `restore_session = true` にすると前回の構成、`startup_workspace = "作業"` にすると保存済みの「作業」を開きます。優先順は起動時のパス指定、名前付きの構成、前回の構成です。

起動中に受け取るパスは同じ場所の編集していないペインを優先します。新しい場所は `external_open = "tab"`（既定）、`"pane"`（単一の場所のみ）、`"window"`（2つ目の窓）から選べます。編集・固定・絞り込み中のペインは置き換えません。

復元先が利用できないときは、親フォルダーなどに置き換えず、元のパスのまま読み取り専用で保持します。接続先を確認したうえで `:refresh` で同じ場所を開き直すか、`:cd 場所` で別の場所を選べます。

## ファイル検索と一覧の絞り込み

`g/` では現在のルートを検索します。`workspace: 報告` のように入力すると、開いている他のペインのうち編集中・絞り込み中・利用不可のものを除いて検索します。ファイル名が既定で、`workspace: path:docs/` で相対パスも検索できます。ドライブ全体の索引は作りません。

- 既定のあいまい検索のほか、`contains:報告`、`exact:報告 1.txt`、`glob:報告?.*`、`re:^報告[0-9]+` が使えます。大文字・小文字は区別しません。形式の指定から末尾までは空白を含めて一つのパターンです。不正な条件では検索しません。
- `workspace: path:ext:md,txt size:>=1KB glob:docs/*` のように、属性はパターンの前に置きます。表示前と選択時にサイズ・更新日時などを再確認します。
- 各ルートでアクセスと実体を確認できた項目だけを合計最大100件まで表示します。検索中に別のルートの応答を待つ必要はありません。
- `Enter` で該当ペインに移動し、`Ctrl+Enter` で直接開きます。選択後にペインや対象が変わると操作を中止します。


`:Filter 作業 ext:txt,md size:>=1KB` のように、現在のペインで展開済みの行を絞り込めます。一致した行とその親を表示し、閉じた枝や未読込の場所は新たに走査しません。索引の完成を待ちません。空の `:Filter` で解除します。

- 名前は部分一致。`ext:` は拡張子、`kind:file,dir,link` は種類、`cloud:true` は取得前のプレースホルダー、`size:` は B/KB/MB/GB（1024 進）、`age:<7d` は更新からの経過時間（s/m/h/d）です。異なる条件は AND、同じ属性の候補は OR。不明な属性値には一致しません。
- 絞り込み後もファイルを編集し、`:w` で計画を確認できます。表示外の行は削除扱いになりません。親フォルダーとリンクは読み取り専用です。新規ファイルはルート直下のみ。階層変更・同名への上書き・折りたたみ操作は解除後に行ってください。
- 未保存の変更があると絞り込みの切替を拒否します。絞り込みは一時的で、適用後の再走査や場所の変更で通常の一覧に戻ります。復旧用の編集記録には各階層で表示外の行を補います。親行の欠落などで補えない場合は、元の一覧と `/!` で始まる編集メモを復元します。メモが残る間は保存できません。内容を確認して編集をやり直してください。

## プレビュー

`Alt+P` / `:FylerPreview` でサイド表示、`<leader>p` / `:FylerPreview!` でポップアップを開きます。サイド表示をクリックするか、`<leader>P` / `:FylerPreview focus` でフォーカスし、矢印キーで移動、PDF は PageUp / PageDown でページ送り、Esc で一覧に戻ります。テキストは先頭部分、画像は最初のフレームを上限付きで表示します。編集中の一覧、未取得のクラウド項目、再解析ポイント、ダウンロード元の印があるファイルなどは対象外です。

[Windows 開発版の受入手順と未検証の範囲](docs/enhancement/review/issue-104-windows.md)

## Windows 版のごみ箱

`:RecycleBin` で全ドライブ、`:RecycleBin D:` で指定ドライブの一覧を表示します。`/` で名前・元の場所・種類・削除日時・バイト数を絞り込み、`j/k` で移動、`s` で順序を反転、`r` で再取得します。検索を始めると選択マークを解除します。

- `Space` で複数選択、`Ctrl+A` で絞り込み結果を選択。マークがなければカーソルの1件が対象です。
- `Ctrl+R` で元の場所に復元、`Ctrl+D` で選択分の完全削除。元の場所に別のファイルがある場合や元フォルダーを安全に照合できない場合、復元は保留します。
- `Ctrl+E` は選択・絞り込みに関係なく、開いた範囲の全件が対象です。確認画面の一覧に含まれない新着項目は消去しません。
- いずれも **Undo 不可**。`Ctrl+Y` で一覧を承認、`Esc` で中止。実行中の `Esc` は処理中の1件が終了してから停止します。結果が不明な場合は再実行せず、起動時の復旧記録と実物を照合してください。

## 設定

`config.toml`、キーマップ、leader key、ブックマークなどの設定は [設定リファレンス](docs/CONFIGURATION.md) を参照してください。

## フィードバック

fyler 内で `:feedback` を実行すると匿名フィードバックを送信できます。
感想、機能リクエストなどなんでも送って頂けると嬉しいです。
送信内容と取り扱いは [プライバシー情報](docs/PRIVACY.md) を参照してください。不具合報告や機能提案は [GitHub Issues](https://github.com/sg004baa/fyler.windows/issues) でも受け付けています。

## 開発

安定版の Rust toolchain (1.92 以上) を用意し、リポジトリのルートで実行します。

Windows ではワークスペース全体をビルド・テストできます。

```powershell
cargo build --workspace
cargo test --workspace
```

Linux では純粋ロジックのテストとワークスペースの check / clippy を実行できます。アプリの実行確認は Windows で行ってください。

```sh
cargo test -p fyler-core -p fyler-pipeline
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

設計とクレート境界の詳細は [設計書](docs/DESIGN.md) を参照してください。

## ライセンス

MIT License または Apache License 2.0 のいずれかを選択できます。詳細は [LICENSE-MIT](LICENSE-MIT) と [LICENSE-APACHE](LICENSE-APACHE) を参照してください。

配布物には日本語とアイコン(Nerd Font)グリフを含む組み込みフォント **Moralerspace Argon HW** を同梱しています。このフォントは SIL Open Font License 1.1 で提供され、ライセンス全文は [crates/fyler-gui/assets/fonts/LICENSE-Moralerspace.txt](crates/fyler-gui/assets/fonts/LICENSE-Moralerspace.txt) を参照してください。
