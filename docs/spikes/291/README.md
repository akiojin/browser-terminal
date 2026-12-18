# #291　PTY を持つプロセスを分離した再起動実験

[Issue #291](https://github.com/akiojin/browser-terminal/issues/291) の判断材料です。2026-12-18 に `f4e318f` を基に、Rust 版の実サーバーとリポジトリのページを使って測定しました。製品の仕様や既定動作を変更する提案の採否は未決です。

## 結果

macOS 27.2.1 arm64、Chrome 159.0.8154.108、bash、Codex CLI 0.177.4、Claude Code 2.1.352。CLI 計測は `6162c90` の試作で実施しました。各 CLI は別の一時領域で 1 回だけ起動し、同じ席で通常停止 3 回、強制終了 3 回を続けました。試行ごとに約 30 秒間、bt 本体が存在しない状態を作りました。

| CLI | bt の停止 | 停止中の作業・同一プロセス・再入力まで成功 | 自動再接続 | 再読み込みして再接続 |
|---|---|---:|---:|---:|
| Codex | SIGINT | 3/3 | 3 | 0 |
| Claude Code | SIGINT | 3/3 | 3 | 0 |
| Codex | SIGKILL | 3/3 | 0 | 3 |
| Claude Code | SIGKILL | 3/3 | 0 | 3 |

通常停止では試作版が既存の `updating` 通知を出します。強制終了ではその通知を出せず、ページは通常の再試行を打ち切ります。新 bt 起動後に接続を 5.5 秒待ち、自動で戻らないときに同じページを再読み込みしました。CLI の再起動、会話の再開コマンド、入力の再送はいずれも使っていません。

[全 12 回の計測表](results/macos.csv) で、次の対応を追えます。

- プロセスは PID と OS の生成時刻（`birth_us`）を組で照合しました。常駐側、シェル、CLI は停止前・中・再接続後で一致した組を 1 組ずつ記載しました。`generation` は常駐側が PTY の生成時に発行した番号です。
- 時刻は Unix ミリ秒です。`off_ms` で旧 bt の終了を観測し、続いて PID の消失を確認しました。`issued_ms` は試験用乱数を渡した時刻、`proved_ms` は次の独立したツール呼び出しによる結果ファイルを観測した時刻です。どの試行でも `off_ms < issued_ms < proved_ms < restart_ms` でした。
- `restart_ms` は起動を要求した時刻、`dom_ms` は復帰した同じ席の端末行に停止中の結果が出た時刻、`answered_ms` は新たな問いへの返答を読んだ時刻です。DOM の検査は表示内容の照合で、描画完了や入力可能になった最初の瞬間の計測には使えません。
- `offset` は bt が保存した履歴の終端、`available` は再接続時の常駐側の出力終端です。`compared` は再入力後に両者が先頭から一致した位置（バイト、各席の累計）です。各席の最終比較は Codex 328,881 バイトと Claude Code 168,825 バイトで、比較範囲に欠落・重複はありませんでした。

### 実際の画面

4 回目は各 CLI の最初の強制終了です。左は旧 bt 終了直前のツール待機中、右は同じタブの再読み込みと追加入力の後です。`DONE-4-…` が停止中の作業結果、`LIVE…` が新しい問いに対する応答です。画像を選ぶと原寸で表示できます。

| CLI | 停止直前 | 再接続・追加応答後 |
|---|---|---|
| Codex | [![Codex 停止直前](results/codex-4-before.png)](results/codex-4-before.png) | [![Codex 再接続後](results/codex-4-after.png)](results/codex-4-after.png) |
| Claude Code | [![Claude Code 停止直前](results/claude-4-before.png)](results/claude-4-before.png) | [![Claude Code 再接続後](results/claude-4-after.png)](results/claude-4-after.png) |

### Windows での補助試験

[GitHub Actions の結果](https://github.com/akiojin/browser-terminal/actions/runs/50204890759) は Windows の ConPTY、PowerShell、Node.js、Edge 159.0.4402.55 の組み合わせです。通常停止で bt の PID は 5492 → 7652、強制終了で 7652 → 4576 になりました。常駐側 5032、PowerShell 4856、Node 6440 は生成時刻を含めて不変でした。停止中に連番は 23 → 34 と 43 → 57 に進み、約 3.5 秒の停止後にどちらも自動再接続できました。復帰後に画面から送った文字列に対する逆順の応答を端末行で確認し、子プロセスが取得した端末幅は 112 → 83 → 110 列でページと一致しました。保存した 326,005 バイトを比較した後、close で 3 プロセスが終了しました。

初回は名前付きパイプのコンパイルに必要な機能指定を追加し、次の試行では Node の resize イベント待ちが時間切れになりました。最終試行では新しい子プロセスから端末の列数を直接読みました。Windows での実エージェントの生存や 30 秒停止からの自動復帰はこの結果からは判断できません。

## 再現手順

[試作コード](../../../rust/spikes/291/) はこのブランチだけで使います。Rust、Node.js、Chrome（Windows では Edge）が必要です。以下のコマンドはリポジトリのルートから実行します。

```sh
cd rust
npm ci --prefix conformance --ignore-scripts
cargo build --locked --bin browser-terminal
cp target/debug/browser-terminal target/debug/bt-baseline
cargo build --locked --features spike291 --bin browser-terminal --example supervisor291
node spikes/291/control.cjs baseline
node spikes/291/control.cjs
node spikes/291/faults.cjs
cargo test --locked --features spike291 --test update_e2e spike291_commit -- --ignored --nocapture
```

- 上記は macOS 用です。Windows では npm、機能付きビルド、引数なしの `control.cjs` を [専用ワークフロー](../../../.github/workflows/spike-291.yml) で実行します。Windows の試験では認証した CLI を使いません。
- `control.cjs` はシェルで連番を出す Node プログラムを実行し、ブラウザーの再起動、bt の再起動、入出力、実際の端末幅、明示 close を比較します。停止時間は約 3.5 秒です。通常版ではブラウザーの再起動で子が残り、bt の再起動で同じタブに新しいシェルが起動しました。
- `faults.cjs` は版不一致、別ホストの介入、ロックとキーの不一致、切断中の自然終了、常駐側の消失を確認します。更新試験はテスト用シェルとローカル配信元を使い、実際の更新・候補失敗時の旧版復帰を通します。
- 実 CLI の試験は macOS でログイン済みの各 CLI を使用します。試験用の公開データだけを使える環境で実行してください。CLI の承認省略オプションを使い、利用枠を消費します。作業フォルダ、bt 設定、ポート、ブラウザープロファイルは試験用です。CLI のログインは実ユーザーのものです。出力先として表示される一時フォルダにはローカル接続用の秘密値・端末の生データも含むため、フォルダ全体を公開しないでください。

```sh
node spikes/291/agents.cjs codex
node spikes/291/agents.cjs claude
```

1. CLI に、まず `./gate N` だけを実行し、その出力を受け取ってから別のツール呼び出しで `./proof N 結果` を実行するよう依頼します。前者は待機に入った印を残します。
2. 試験ドライバーが印と画面を確認して bt 本体だけを停止します。終了確認後に初めて乱数を作り、待機中のツールに渡します。後者が引数と乱数を照合して書いたファイルを新 bt の起動前に確認します。
3. 同じ設定で新 bt を起動し、同じ席の画面に `DONE` が戻ることを確認します。新しい乱数で別の応答を求め、画面とファイルを照合します。実測では初回の CLI 起動と最後の明示 close を対話的に行い、中間の 6 回は同じ `run` 関数で連続測定しました。

## 試作の境界

試験ドライバーが常駐側と bt を別々に起動します。データ領域ごとに 1 席で、常駐側は出力全体を一時ファイルに残します。再接続では保存済み部分のハッシュ、席 ID、割当、ロックの版を確認します。不一致や通信喪失時には試験用 bt が終了コード 75 で停止します。製品用の復旧 UI は含みません。

長期の出力保持、画像変換を含む履歴、複数席の分離、常駐側の配布・更新・自動起動、Windows のログオン別アクセス制御や全起動経路、OS 再起動後の生存は未検証です。常駐側そのものを失った場合の新規シェル復元は [#254](https://github.com/akiojin/browser-terminal/issues/254) に残ります。
