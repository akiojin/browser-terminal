# POSIX PTY タスク：Rust サーバーを macOS／Linux で動かす

browser-terminal Rust 置き換え（0.5.0）の前提作業。現行の Rust 実装は Windows（ConPTY）専用で、
POSIX 側の PTY はスタブのまま。ここを実装して、Rust サーバーが macOS／Linux でも動き、
適合ハーネスの POSIX 専用項目（SUITE-MAPPING の欠落12：ログインシェル、OS から読む cwd 等）が
埋まる状態にする。設計の正本は `specs/BT-008-conformance-and-verification.md` と
`specs/BT-006-config-and-compatibility.md`、既存の `Pty` トレイトと Windows 実装が形の基準。

## 作業の置き場

- ブランチ `feature/rust-posix-pty`（develop から作成済み。本書もこのブランチにある）
- Windows 機の既存 worktree（phase1 用）でこのブランチへ切り替えるか、新しい worktree を切るかは席の判断でよい
- 検証は Windows 機だけで完結しない：CI の ubuntu／macos ジョブと、このタスクの報告をもとに
  別途 Linux 実機（VM）確認が入る。席は CI 緑までを担う
- セッションは継続する（スライスごとに作り直さない）

## 作るもの

### 1. POSIX PTY の実装（既存 `Pty` トレイトの POSIX 側）

- openpty 相当の確保、シェルの解決と起動、読み書き、リサイズ（TIOCSWINSZ）、
  終了とドレイン（EOF まで読み切る。Windows 側の「ClosePseudoConsole 後に残る末尾」と同じく、
  終了直前の出力を落とさない）
- シェル解決は Node 版の POSIX 挙動に合わせる（ログインシェルとしての起動を含む）
- cwd の追従：OSC 7 が来ない環境では OS から読む Node 版の挙動に合わせる
- 既存の知見：旧 rust-impl ブランチに Unix PTY を開く／シェルを解決する知見がある
  （流用する場合は出典を明記。設計判断は現行設計が正本で、旧実装の構造は持ち込まない）

### 2. サーバー全体の POSIX ビルドと起動

- `cargo build` が Linux／macOS で通り、サーバーが起動してセッションを作れるところまで
  （slice 1 で x86_64-linux のクロスチェックが tower-layer の問題で落ちた件も解消する）
- プラットフォーム差は PTY とパスの周辺に閉じ込め、coordinator／store／server の共通部は分岐させない

### 3. 適合ハーネスの POSIX 実行

- `rust/conformance` が Linux／macOS でも両サーバー（Node 参照と Rust）を回せるようにする
- POSIX 専用チェック（ログインシェル、cwd、ファイルモード等）を追加し、
  `rust/conformance/SUITE-MAPPING.md` の欠落12を「埋まった」に更新する
- CI の rust ジョブ（ubuntu／macos）でハーネスの POSIX 分が走るようにする

## 作らないもの

- macOS の TCC／権限まわり（スパイク S6、7th 段階の担当）
- 7th への適用、実機の目視確認（別途）
- Windows 側の挙動変更

## テスト（TDD・異常系・E2E を完璧に）

- PTY 単体：起動できないシェル、即終了するシェル、大量出力、リサイズ連打、
  終了直前の出力が落ちないこと、日本語の往復
- ハーネス：POSIX 専用項目を含む全チェックが Linux で緑（Node 参照側の既知 FAIL は従来どおり固定）
- 実ページを駆動する E2E（Playwright headless）で作成・入力・再接続を確認する

## 完了条件

- cargo test 緑（ubuntu／macos の CI を含む）、ハーネス緑、CI 緑
- PR を作成して止まる（**マージはしない**。判断はオーナー）
- PR 本文に、項目ごとの結果と、実機（VM／7th）でしか確認できない残事項を分けて書く
