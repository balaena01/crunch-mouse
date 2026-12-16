---
name: chrome-focus-lab
description: Windows で Chrome のバックグラウンド操作が前面の窓やキーボードの入力先を変えるときに使う。scratch の専用窓で操作ごとに HWND と PID を記録し、STRICT_ISOLATED での再現結果を比較する。
metadata:
  crunch-icon: "⌨"
---

# Chrome の前面化を調べる

1. Windows の PowerShell でリポジトリのルートから実行する。以下のスキル相対パスはインストール先を基準に絶対パスに直す。セッション情報の scratch 末尾名を使う。Node.js、Python 3、Chrome が必要。

   ```powershell
   $lab = 'scripts/run-focus-lab.mjs'
   $leaf = '<今回の末尾名・16進数12桁>'
   node $lab check $leaf
   ```

   `scratch ok` と有効な `fg`、`focus` を確認する。検査に失敗したら止める。スクリプトは作業フォルダ外の scratch を確認後、子プロセスの TEMP と TMP をそこに向ける。

2. 起動時に前面が変わってもよい時間に、専用窓を開く。既存の大富豪窓や普段のプロファイルは操作しない。

   ```powershell
   $opened = node $lab open $leaf | ConvertFrom-Json
   $run = $opened.run
   $opened.after.target
   ```

   `exitCode` が 0 で、`list_windows` にタイトルの $run、窓の識別番号 HWND、所有 PID が合う窓が一つだけあることを確認する。起動前後は `open.json` に別記される。専用窓が前面なら、人が元の窓に戻してから続ける。強制的に前面を切り替えない。

3. crunch-mouse の `get_state` と実行設定で STRICT_ISOLATED を確認する。専用窓だけを `assign_window` し、`screenshot` で入力欄を特定する。次の2行の間で MCP の `click` を入力欄に1回だけ送る。まとめて実行しない。

   ```powershell
   node $lab before $leaf $run strict-click
   # before 成功後に1操作。応答とページの反映を確認する。
   node $lab after $leaf $run ok
   ```

   操作が拒否された、または届いたか不明なら `ok` を `failed` に替える。入力欄の click 表示を確認できたら、同じ手順でラベルを `strict-type` にし、`type_text` で `lab123` を送り、欄の値を確認する。物理入力や再送はしない。異常時も最後に必ず `unassign_window` する。

4. 修正前と修正後で手順2から同じ順序で繰り返す。両方とも STRICT_ISOLATED のままにする。各回の結果を次の表で比べる。

   ```powershell
   Get-ChildItem -LiteralPath (Join-Path $env:CRUNCH_SCRATCH $run) -Filter 'result-*.json' |
     Sort-Object Name | ForEach-Object { Get-Content -Raw -LiteralPath $_.FullName | ConvertFrom-Json } |
     Format-Table label,operation,@{n='前面';e={"$($_.before.fg) → $($_.after.fg)"}},@{n='入力先';e={"$($_.before.focus) → $($_.after.focus)"}},fgChanged,focusChanged,exitCode
   ```

   終了コードは計測スクリプトの値。0 は操作成功かつ両方不変、1 は変化・操作失敗・取得不能など、2 は検査や実行のエラー。入力先は前面スレッドの HWND で、ページ内の要素は画面で確認する。途中で人が操作した場合は判定を保留する。前後だけでは一瞬の変化は分からない。終了時は専用窓だけを閉じ、Chrome 全体を終了しない。
