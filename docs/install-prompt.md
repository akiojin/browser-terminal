# AI エージェントに貼る導入プロンプト

browser-terminal の導入と版指定アップデートは、対象マシンで動いている
AI エージェント（Claude Code、Codex など）に下のプロンプトを貼るだけで
完了します。人がやることは、プロンプトを貼ることと、最後にエージェント
から渡される URL をブラウザで開くことだけです。

この文書は v0.4.0-rc.8 以降の製品挙動を前提に書かれています（Windows の
切り離し起動、自動起動の Run キー・フォールバックなど）。それより古い版
が入っているマシンでは、まず「既存インストールの版指定アップデート」
（プロンプト本文の手順 9）で rc.8 以降へ上げてから、自動起動などの設定
を行ってください。

前提：導入先のマシンに Node.js 18 以上（推奨 20 LTS）と git が入って
いること。入っていない場合、エージェントは勝手にインストールせず
報告して止まります。

## プロンプト本文（このままコピーして貼る）

```
あなたはこのマシンに browser-terminal を導入（または版指定アップデート）する担当です。以下の手順を順に実行し、各手順の「確認」で期待結果と一致することを確かめてから次へ進んでください。期待と違う結果が出たら、推測で別手段に切り替えず、手順内の対処→トラブルシューティング表の順に当たり、それでも解決しなければエラー全文を添えて報告し停止してください。最後に指定フォーマットで報告してください。

## 0. 全体ルール
- 最初に OS を判定する（Windows / macOS / Linux）。この文書は OS で手順が分かれる。自分の OS の手順だけを実行する。
- token の値は、報告文・チャット・コマンドの出力表示に絶対に含めない。token は設定ファイルから読み、疎通確認と開く URL の生成にだけ使う。コマンドライン引数や環境変数に token を書く場合も、実行後に値が画面やログに残らないようにする。
- エラーが出たらエラー全文を保持する（要約で済ませない）。報告には全文を使う。

## 1. 前提チェック
- 次を実行する：`node --version`、`npm --version`、`git --version`
- 確認：Node が 18 以上（例：v20.x）。入っていない／古い場合は Node のインストールを試みず、その旨を報告して停止する。

## 2. 新規導入（既に導入済みのマシンは手順 9 へ）
- 導入先は `~/tools/browser-terminal`（Windows は `%USERPROFILE%\tools\browser-terminal`）。
- `git clone https://github.com/akiojin/browser-terminal.git <導入先>` を実行する。
- `cd <導入先>` して `npm install` を実行する。PTY 用のネイティブモジュール（node-pty）が入るので、エラーが出たらエラー全文を報告して停止する（別の手段で無理に進めない）。
- 確認：`node src/tray.js status` で次の形式が出ること（server はまだ stopped でよい）：
    config: <設定ファイルのパス> (not created yet) または (present)
    version: v0.4.0
    server: stopped (port 17337)
    autostart: off

## 3. 起動
起動は必ず「ターミナルから切り離された」形にする。理由：Windows では端末（ターミナル）のコンソールに付着した node プロセスは、そのターミナルを閉じた瞬間に一緒に終了する。フォアグラウンド起動（`node src/tray.js` をそのまま実行）は動作確認専用で、常駐には使わない。

- Windows（どちらか）：
  - 推奨：導入先で `node src/tray.js start`。内部で VBS ラッパー（wscript.exe 経由・非表示・コンソールなし）から起動するので、ターミナルを閉じても終了しない。
  - 同等の手動方法：PowerShell で `Start-Process node -ArgumentList 'src\tray.js' -WorkingDirectory $PWD -WindowStyle Hidden`
- macOS / Linux：導入先で `node src/tray.js start`（OS のサービス登録がある場合はそちらへ委譲される）。サービス登録を使わない素の常駐にしたい場合のみ `nohup npm start > server.log 2>&1 &` でもよいが、その場合も起動確認は下の status で行う。
- 確認：`node src/tray.js status` で `server: running (port 17337)` と出ること。出なければ起動ログ（macOS: ~/Library/Logs/browser-terminal.log、Windows/Linux: 設定ファイルと同じフォルダの server.log）を確認し、エラー全文を報告して停止する。

## 4. 疎通確認
- 設定ファイル（末尾「設定ファイルの場所」）を開き、token の値を読み取る（値は表示・報告しない）。
- 次の2つを確認する（Windows の PowerShell では curl は Invoke-WebRequest の別名なので、必ず curl.exe と書く）：
  - トークンなし: `curl -o /dev/null -w '%{http_code}' http://127.0.0.1:17337/` → 401
  - トークンあり: `curl -o /dev/null -w '%{http_code}' -H 'Authorization: Bearer <token>' http://127.0.0.1:17337/` → 200
- 確認：401 と 200 の両方が返ること。接続自体できない場合は手順 3 の起動が成立していない。手順 3 に戻る。

## 5. セッション作成（spawn）スモークテスト
- 疎通確認だけでは不十分です。実際にシェルを1つ起動できること（pty の spawn が成功すること）まで確認します。過去に、node-pty の `prebuilds/*/spawn-helper` に実行権限が無く、全セッション作成が `posix_spawnp failed.` で失敗したのに HTTP と認証は正常、という障害がありました。これを導入直後に検出するためのステップです。
- 導入ディレクトリで、環境変数 `BT_TOKEN` に手順4で読み取った token を入れて（値は表示・報告しない）次を実行する：
  - bash/zsh: `BT_TOKEN=<token> node -e '<下のスクリプト>'`
  - PowerShell: `$env:BT_TOKEN = '<token>'; node -e '<下のスクリプト>'`（実行後に `Remove-Item Env:BT_TOKEN` で消す）
  `node -e 'const WebSocket=require("ws");const token=process.env.BT_TOKEN;if(!token){console.error("SMOKE FAIL: BT_TOKEN is not set");process.exit(1);}const ws=new WebSocket("ws://127.0.0.1:17337/ws?token="+encodeURIComponent(token)+"&session=new");const timer=setTimeout(()=>{console.error("SMOKE FAIL: timeout (10s)");process.exit(1);},10000);ws.on("message",async(data)=>{let msg;try{msg=JSON.parse(data.toString());}catch(e){return;}if(msg.type==="session"){clearTimeout(timer);console.log("SMOKE OK: session created ("+msg.name+")");try{await fetch("http://127.0.0.1:17337/sessions/"+msg.id+"?token="+encodeURIComponent(token),{method:"DELETE"});}catch(e){}ws.close();process.exit(0);}if(msg.type==="error"){clearTimeout(timer);console.error("SMOKE FAIL: "+msg.message);process.exit(1);}});ws.on("error",(e)=>{clearTimeout(timer);console.error("SMOKE FAIL: "+e.message);process.exit(1);});'`
- 確認：`SMOKE OK` が出ること（作成したセッションはスクリプトが削除する）。
- `SMOKE FAIL: spawn shell failed: posix_spawnp failed.` の場合は spawn-helper の実行権限が原因の可能性が高い。現行のサーバーは起動時に権限を自動修復するので、`node src/tray.js stop` → `node src/tray.js start` で再起動してからもう一度だけ再実行する。それでも失敗する場合は、`ls -l node_modules/node-pty/prebuilds/*/spawn-helper`（Windows では不要。Windows で同症状ならエラー全文）の結果とエラー全文を報告して停止する。

## 6. 版数の読み方（重要・混同しやすい）
- `node src/tray.js status` の `version:` は「ディスク上のコード」の版数（package.json の値）。
- 稼働中サーバー自身の版数は `GET http://127.0.0.1:17337/version`（要 token。疎通確認と同じ Authorization ヘッダー）で読み、`{"name":"browser-terminal","version":"...","pid":...}` の version がそれ（pid は応答しているプロセスの PID。rc.23 以降）。
- git のタグをチェックアウトした導入では、タグ名が v0.4.0-rc.7 のような RC でも package.json は基準版（例：0.4.0）のままで、status には `v0.4.0` と出る。これは正常（RC のサフィックスはリリースバンドル側にだけ刻まれる）。「ディスク版数＝タグの基準版」かつ「/version の版数＝同じ」であれば、そのタグのコードが動いていると判断する。
- なお、RC チャンネル購読中（手順 8 の Developer mode）は、この基準版表示のままでも、同じ基準版の新しい RC（例：0.4.0 表示で 0.4.0-rc.9）がトレイ／`update apply` の更新として提供されるのが現行仕様（基準版チェックアウトはその版の RC サイクルの途中とみなす）。同基準版の RC があるはずなのに「up to date」と出る場合は、導入側の版がこの扱いより古い可能性があるので、手順 9 で最新のタグへ上げてから再確認する。
- 確認：status の version と /version の version が一致すること（基準版への読み替え込み）。一致しなければ「古いプロセスが残っている」状態なので、`node src/tray.js stop` → `node src/tray.js start` で入れ替えてから再確認する。

## 7. ログイン時の自動起動
- 推奨はトレイの機能で登録する（OS ごとの登録方式の差を製品側が吸収する）：
  - 導入先で `node src/tray.js autostart on` を実行する。GUI からならトレイメニューの「Start at login」でも同じ。
  - Windows：スケジュールタスク（タスク名 browser-terminal、VBS ラッパーを wscript.exe で起動）で登録する。環境によっては schtasks /create が「アクセスが拒否されました」で弾かれることがあるが、その場合は自動で HKCU レジストリの Run キー（HKCU\Software\Microsoft\Windows\CurrentVersion\Run、値の名前 browser-terminal、値 wscript.exe "<設定フォルダ>\start-browser-terminal.vbs"）へフォールバック登録される。どちらの方式で登録されても正常。
  - macOS：LaunchAgent、Linux：systemd ユーザーユニットとして登録される。
- 確認：`node src/tray.js status` の `autostart:` が off 以外（on 相当）になること。Windows で内訳まで確認したい場合は `schtasks /query /tn browser-terminal` と `reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v browser-terminal` のどちらかで登録が見えること。
- 注意：自動起動を手作業（レジストリ直接編集など）で作らない。製品の登録と二重になると、status の表示や off の処理と食い違う。

## 8. Developer mode（RC チャンネルの購読）
- 正式版だけでなく RC（リリース候補）も検知したいマシンでは、トレイメニューの「Developer mode」をオンにする（設定ファイルの `update_channel = "rc"` と等価。"stable" が既定で、正式版だけを追う）。
- エージェントが代行する場合は、設定ファイルの update_channel 行を直接編集せず、まずトレイが起動している状態で GUI 操作を試みる。GUI が使えない環境では、設定ファイルを編集して `update_channel = "rc"` を1行追加し、サーバーを再起動する（`node src/tray.js stop` → `node src/tray.js start`）。
- 確認：設定ファイルに `update_channel = "rc"` の行があること。その後の `node src/tray.js status` で、新しい RC がある場合は `update: v<版数> available` の行が出る（RC が無い場合は出ないのが正常）。

## 9. 既存インストールの版指定アップデート
指定された版（タグ名。例：v0.4.0-rc.8）へ既存の導入を切り替える手順。新規導入の場合は不要。
1. 導入先で `git status --porcelain` を実行し、ローカル変更を確認する。
   - `package-lock.json` の変更だけなら破棄してよい（npm install が作り直す生成物）。`git checkout -- package-lock.json` で戻す。この変更が残っていると、タグへの checkout が「Your local changes to the following files would be overwritten by checkout」で止まる。
   - それ以外のファイルに変更がある場合は、勝手に破棄せず報告して停止する。
2. `git fetch origin --tags` を実行する。
3. `git checkout v<指定された版>` を実行する。
4. `npm install` を実行する。
5. `node src/tray.js stop` → `node src/tray.js start` で再起動する（Windows では手順 3 の切り離し起動になる）。
6. 確認：手順 6 の読み方で、`node src/tray.js status` の version と /version の version の両方が、指定版（タグの場合はその基準版）と一致すること。
- 補足：普段の追随アップデートは、トレイの「Update available」または `node src/tray.js update apply`（製品組み込みの更新。セッションが生きている間は安全のため適用されない）でも行える。版を固定したい場合だけこの手順 9 を使う。

## 10. 開き方の案内
- 一番確実なのはトレイ経由：トレイメニューの「Open in browser」、または導入先で `node src/tray.js open`。token 付き URL が既定ブラウザで開く。
- URL を直接使う場合は `http://127.0.0.1:17337/?token=<token>`。この URL はトークンを含むので、このマシンの利用者本人にだけ伝える（公開の場所に貼らない）。
- ブラウザで「Access token required」（token 入力欄）が出た場合は、token なしで開いたということ。token を手で打つのではなく、上のトレイ経由で開き直す。token をコピーしたい場合はトレイメニューの「Copy token」または `node src/tray.js copy-token`。

## 11. トラブルシューティング（症状 → 原因 → 対処）
| 症状 | 原因 | 対処 |
|---|---|---|
| ターミナルを閉じたらトレイから bt が消えた／サーバーが止まった | フォアグラウンド起動でコンソールに付着していた（Windows） | 手順 3 の切り離し起動（`node src/tray.js start` または Start-Process -WindowStyle Hidden）で上げ直す |
| `git checkout v...` が package-lock.json のローカル変更で止まる | 以前の npm install が lockfile を書き換えた | `git checkout -- package-lock.json` で破棄してから checkout し直す（手順 9-1） |
| Start at login を押してもチェックが付かない／autostart on が schtasks の「アクセスが拒否」で失敗する | その環境ではタスク作成が拒否される | rc.8 以降は Run キーへ自動フォールバックする。`node src/tray.js status` の autostart 表示と、`reg query "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v browser-terminal` で登録を確認する。rc.8 未満なら先に手順 9 で上げる |
| ブラウザで「Access token required」が出る | token なし URL で開いた | 手順 10 のトレイ経由（Open in browser）で開き直す |
| status の version と思っていた版が違う／タグ名の RC サフィックスが出ない | status は package.json の基準版を表示する仕様 | 手順 6 の読み方で /version と突き合わせて判断する |
| status は running なのに版が古いまま | 入れ替え前の古いプロセスが残っている | `node src/tray.js stop` → `node src/tray.js start` して /version で再確認（手順 6） |
| セッション作成が `posix_spawnp failed.` で失敗する（HTTP は正常） | node-pty spawn-helper の実行権限喪失 | 手順 5 の再起動→再試行。それでも駄目なら起動ログと spawn-helper の権限一覧を添えて報告 |
| ポート 17337 に接続できない | サーバー未起動、または別プロセスがポートを使用 | `node src/tray.js status` で状態確認。未起動なら手順 3 で起動。競合が疑われる場合はポート使用プロセスを特定して報告（勝手に kill しない） |
| アップデートが `downloading` のまま進まず、結果が `in-progress` で止まる（rc.20 以前・Windows） | `fs.rmSync` の再帰削除がその環境の Node でプロセスごと落ちる（終了コード 0xC0000409、例外もログも残らない。Issue #48） | rc.21 以降で修正済み。壊れたアップデーターでは自己修復できないため、手順 9 の git 経由で rc.21 以降へ一度だけ上げてから、以降は製品アップデーターを使う |
| status が `last update: ... succeeded — restart could not be confirmed: ...` と出て、server が stopped | アップデート自体は成功したが、入れ替え後のサーバーを起動し続けられなかった（rc.23 以降はこの状態を成功と分けて記録する。Issue #68） | 版は新しいものに入れ替わっているので、手順 3 で起動し直す。原因調査には設定ファイルと同じ場所の `update.log`（再起動の計画・起動した PID・各確認で応答した PID）と `tray.log`（アタッチした PID）を添えて報告する |

## 設定ファイルの場所（初回起動時に自動生成、権限 600）
- macOS: ~/Library/Application Support/browser-terminal/config.toml
- Linux: ~/.config/browser-terminal/config.toml
- Windows: %APPDATA%\browser-terminal\config.toml

## 報告フォーマット
- 導入先パス：
- OS：
- Node / npm のバージョン：
- 起動方法：（使ったコマンド。切り離し起動になっているか）
- 疎通確認：LISTEN 可否／401／200 の結果
- スモークテスト：SMOKE OK／FAIL（FAIL の場合はエラー全文）
- 版数：status の version（ディスク）／ /version の version（稼働中）
- 自動起動：autostart の状態（Windows はタスク／Run キーのどちらで登録されたか）
- チャンネル：stable／rc（update_channel の値）
- 設定ファイルのパス：
- 開く URL：（token を含むため、この報告を受け取る本人の画面でのみ提示する。公開ログに残す場合は URL を書かず「トレイの Open in browser を使用」と書く）
- 問題があればその内容：（エラー全文を含む）
```

## 補足（人向け）

- サーバーは起動時に node-pty の spawn-helper の実行権限を点検し、無ければ自動で修復して起動ログに記録します。あわせて spawn の自己診断（self-check）結果も起動ログに出るので、導入直後のセッション作成失敗はまず起動ログで分かります。
- 止め方：`node src/tray.js stop`（導入先で実行）。トレイの Quit でもサーバーごと終了します。
- 普段の更新：トレイの「Update available」または `node src/tray.js update apply`。版を固定したい場合はプロンプト本文の手順 9（タグ checkout）を使ってください。
- エージェント向け API を使う場合は、設定ファイルの `api_enabled = true`
  に変更して再起動する（既定はオフ。API の使い方は README の "Agent API" 節）。
- 入力も出力もないセッションを自動で閉じたい場合は、設定ファイルの
  `idle_timeout_minutes` に分数を指定する（既定 0 ＝ 無効）。
- 手動で入れる場合の手順は README の "Install" 節にあります。
