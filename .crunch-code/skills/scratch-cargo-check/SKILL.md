---
name: scratch-cargo-check
description: Rust ワークスペースで変更したクレートだけを cargo check と cargo test で確認するときに使う。ビルド出力、一時ファイル、ログを CRUNCH_SCRATCH 配下に置き、終了コードと最初のエラーをクレート別にまとめる。
metadata:
  crunch-icon: "🧪"
---

# 変更したクレートを検査する

1. ワークスペースのルートで `git status --short --untracked-files=all` を読み、今回の変更に関係する Cargo.toml の `[package].name` を確認する。関係のない差分や全クレートを一括で選ばない。
2. 作業ディレクトリはルートのまま、`scripts/scratch-cargo.mjs` をこのスキル内の実際のパスに置き換える。対象ごとに `-p` を付けて実行する。

   ```powershell
   node scripts/scratch-cargo.mjs -p crunch-mouse-core -p crunch-mouse-runtime
   ```

3. `CRUNCH_SCRATCH` が未設定、または作業ツリー内なら停止する。通常の一時フォルダに切り替えない。`--dry-run` で実行予定だけ確認できる。Cargo.lock の作成・更新が必要な場合は `--locked` の失敗を報告する。
4. check に失敗したクレートは test を省き、残りを続行する。summary.json と各ログを確認し、クレート、check と test の終了コード、最初のエラー、ログの場所を表で報告する。SKIP は未実行。終了コード 0 でもテストが 0 件ならその旨を書く。
