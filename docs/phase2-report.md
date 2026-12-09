# Phase 2 実装・検証レポート（マルチエージェント並列制御・WGCプール・監査ログ）

## 1. 実装した機能（FR-012 / FR-015〜019 / FR-023 / FR-029）

- **型付き操作資源マネージャと排他制御** (`crates/crunch-mouse-core/src/resources.rs`): 8種の操作資源（`Window` / `UiElement` / `Process` / `AppSession` / `Clipboard` / `ForegroundFocus` / `PhysicalInput` / `DisplayConfiguration`）に対し、`SharedRead`（並列読取許可）と `ExclusiveWrite`（排他書込）、待機ポリシー（`FailFast` / `WaitTimeout`）、DFSによる循環待ち（デッドロック）検出・拒否、`STRICT_ISOLATED` での共有物理資源取得禁止、同一プロセス別ウィンドウ間の競合制御を実装。
- **ダイアログ・子ウィンドウ追跡とオプトイン継承** (`crates/crunch-mouse-core/src/dialog.rs`, `crates/crunch-mouse-win32/src/dialog.rs`): `GW_OWNER` と PID で親ウィンドウ配下のダイアログを検出・分類。オプトイン時のみ非昇格の所有ダイアログを継承許可し、昇格プロセス（`is_elevated == true`）およびシステムダイアログ（`consent.exe` 等）の自動継承は常に拒否。
- **人間操作優先・自動一時停止** (`crates/crunch-mouse-core/src/human.rs`, `crates/crunch-mouse-win32/src/human_monitor.rs`): グローバル入力フックを使わず `GetLastInputInfo` + `GetForegroundWindow` + `GetCursorPos` を50ms周期で非ブロッキング監視。AI取得ウィンドウへの人間介入で対象エージェントを `PausedByHuman` へ遷移し、4種の再開ポリシー（`AutoAfterIdleMs` / `ExplicitResume` / `Replan` / `Abort`）に対応。
- **異常終了・切断・ウィンドウ終了時の自動解放** (`engine.rs`, `runtime.rs`, `server.rs`): MCP stdio 切断（EOF）、エージェントリース期限切れ、操作中の対象ウィンドウ終了時に、保持ロック・仮想カーソル・押下中ボタン/キー/ドラッグ状態を自動解放。合成の解放メッセージは対象 `WindowId` の生存・同一性を再検証した場合のみ送信。
- **操作前後の結果検証** (`runtime.rs`, `capture_pool.rs`): UIAツリーハッシュおよび対象周辺ROIのピクセルハッシュを操作前後で比較し、変化が確認できた場合のみ `Verified`、配送成功でも変化未確認なら `Unverified` を返却。
- **WGC セッションプール** (`crates/crunch-mouse-win32/src/capture_pool.rs`): 専用 WinRT MTA ワーカースレッド上で `WindowId` ごとに `Direct3D11CaptureFramePool` + `GraphicsCaptureSession` を最大8セッション・TTL 30秒で保持。リサイズ・最小化・終了時に自動無効化し、`WARP` / `PrintWindow(PW_RENDERFULLCONTENT)` フォールバックと明示エラー（`Minimized` / `ProtectedContent`）を維持。
- **構造化監査ログ・イベントストリーム** (`engine.rs`, `runtime.rs`, `tools.rs`): リングバッファ＋任意JSONLファイル出力（`--audit-log`）を実装。`sensitive: true` または UIA `IsPassword == true` の文字列は `[REDACTED]` に置換。FR-023 全カテゴリのイベントを `get_events`、監査ログを `get_audit_log`、ロック一覧を `get_locks` ほか計7つの Phase 2 MCP ツールで公開（既存19ツールは完全後方互換）。

---

## 2. Phase 2 実測結果（`.\target\release\crunch-mouse.exe probe --json`）

計測環境: Windows 11 Home Build 26300 (x64) / Intel Core i7-12700 (12C/20T) / 32GB RAM / RTX 3080 / `rustc 1.100.1`（releaseビルド）。

| 計測項目 | 実測値 | 評価 |
| --- | --- | --- |
| WGC コールドキャプチャ（初回セッション生成込み） | **138.086 ms** | 初回のみ発生 |
| WGC ウォームキャプチャ（プール再利用・10回・PNGエンコード込み） | 平均 **0.619 ms** / P95 **0.690 ms**（理論 **~1,614.8 FPS**） | コールド比 **223.0倍高速化**（1〜30 FPS目標を大幅にクリア） |
| 遮蔽下ウォームキャプチャ（`wgc_hw_pooled`） | **0.700 ms**（対象ピクセル正常取得） | 達成 |
| 4エージェント並列操作（4ウィンドウ×各20操作＝計80操作） | 合計 **444.073 ms**（**180.2 ops/s**） | 競合拒否 `true` / 干渉 0件 |
| 操作結果検証（FR-012） | 実変更 `Verified = true` / 無変化Move `Unverified = true` | 誤判定なし |
| 全フェーズ合計の非干渉性 | 物理カーソル変化 **0件** / フォーカス奪取 **0件** / 対象外入力 **0件** | `STRICT_ISOLATED` 維持 |

---

## 3. Phase 2 で確認された Windows 11 の技術的知見

- **終了済みウィンドウに対する `GraphicsCaptureSession::Close()` のブロック**: 同一プロセス内で生成したウィンドウが先に破棄された（`!IsWindow(hwnd)`）後に `GraphicsCaptureSession::Close()` / COM `Release` を同期実行すると、Windows 11 の DWM キャプチャ破棄処理がブロックする場合がある。対象ウィンドウ生存時は同期クローズを行い、終了済みウィンドウの場合は `Direct3D11CaptureFramePool::Close()` で GPU バッファを即時解放した上でセッション解放を独立スレッドへ逃がすことで、エンジンおよびテストのデッドロックを完全に回避した。

---

## 4. 自動テスト結果（`cargo test --workspace`）

- `crunch-mouse-core` (`core_tests.rs`): **9 passed**（資源共有読取・排他競合・循環待ち検出・`STRICT_ISOLATED` 禁止、人間介入一時停止・自動/明示/中止再開、ダイアログ継承と昇格/UAC拒否、異常終了・ウィンドウ終了・リース期限切れ解放、パスワード `[REDACTED]` 監査ログ）
- `crunch-mouse-win32` (`win32_integration.rs`): **3 passed**（4体並列操作とロック競合、WGCプール高速化、実変更`Verified`/無変化`Unverified`、所有ダイアログ検出とオプトイン継承、人間介入一時停止、操作中ウィンドウ終了時のロック・ボタン自動解放、JSONL機密マスク）
- `crunch-mouse-mcp` (`mcp_e2e.rs`): **3 passed**（全26 MCPツール E2E、stdio切断時のカーソル・ロック自動解放、ループバックHTTP Bearer認証）
- `cargo clippy --workspace --all-targets -- -D warnings`: **警告 0件**
