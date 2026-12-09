# crunch-mouse Phase 4 完了レポート（互換性・拡張性・VLM最適化・リプレイ・Linux展開調査）

## 1. Phase 4 実装サマリー

Phase 4 では、`docs/requirements.md`（Section 15 Phase 4 / FR-005 / FR-011 / FR-012 / FR-026 / FR-028 / FR-030）に基づき、以下 5 領域を実装・検証した。既存の Phase 1〜3 機能（31 MCP ツール、Lean 4 形式検証カーネル、WGC プール、キャラクターカーソル、非干渉 `STRICT_ISOLATED`）との後方互換性を維持している。

1. **CDP 入力・観測バックエンド（`crates/crunch-mouse-win32/src/cdp.rs`）**
   - Chrome / Edge / VS Code / Electron のローカルデバッグポートに対し、FR-028 のループバック限定ポリシー（`127.0.0.1` / `localhost` / `::1` のみ許可、外部ホストは即拒否）を適用。
   - 外部クレートを追加せず標準 `TcpStream` 上に最小 RFC 6455 WebSocket クライアントと HTTP `/json/list` ターゲット探索を実装。
   - `Input.dispatchMouseEvent`（移動・クリック・ダブルクリック・ドラッグ・ホイール）、`Input.insertText`（日本語含む Unicode 入力）、`Input.dispatchKeyEvent`、`Runtime.evaluate`（要素操作）、`Page.captureScreenshot`、`Accessibility.getFullAXTree`（フォールバック `DOM.getDocument`）を実装。
   - 取得した AX / DOM ツリーは常に `untrusted_external_data = true` を付与（FR-026）。
   - `BackendSelector` において `Win32Message` より高優先（`AppAdapter` → `Cdp` → `Win32Message` → `UiAutomation`）で自動選択され、`STRICT_ISOLATED` では `SendInput` へのフォールバックを禁止。

2. **プラガブル Application Adapter 基盤と Blender 向けプロトタイプ（`crates/crunch-mouse-core/src/adapter.rs`, `crates/crunch-mouse-win32/src/app_adapter.rs`）**
   - `AppAdapter` トレイト、`AdapterRegistry`、`AppAdapterBackend` を `crunch-mouse-core` に追加。
   - OpenGL / Vulkan 描画で Win32/UIA から内部構造が見えにくいアプリ（Blender、DAW、CAD 等）向けに、ループバック限定 JSON-RPC 2.0 + Bearer 認証対応の `JsonRpcAppAdapter` と `blender_ipc` プリセット（`blender.exe` 対象、意味的操作 `select_object` / `transform` / `set_mode` / `render_preview` / `invoke_operator`）を実装。

3. **操作履歴リプレイ（`crates/crunch-mouse-core/src/replay.rs`, `crates/crunch-mouse-win32/src/runtime.rs`, `crunch-mouse replay`）**
   - `AuditEntry` に `action_payload: Option<InputAction>` を追加。`sensitive == true` または UIA `IsPassword` 検出時は必ず `None` と `[REDACTED]` を記録し、機密平文を一切保存しない。
   - `ReplayMode::Visual`（デフォルト）: 透明オーバーレイ上でのみ仮想カーソルの移動・クリック波紋・ラベルを再生し、OS 入力を一切送出しない。
   - `ReplayMode::Execute`: `[REDACTED]` エントリを自動スキップし、すべてのステップで実行時の `WindowId` 生存（HWND 再利用拒否）、権限、`OperationMode`、Lean 4 形式検証カーネルを再検証する。

4. **高度な画像差分検証と VLM 向け画像最適化（`crates/crunch-mouse-core/src/diff.rs`, `crates/crunch-mouse-win32/src/capture.rs`, `capture_pool.rs`）**
   - 純 Rust のピクセル差分エンジン `compute_image_diff` を実装し、変化ピクセル比（`diff_ratio`）、正規化平均絶対誤差（`mean_abs_diff`）、輝度 SSIM（`ssim`）、16×16 タイル連結による変化矩形リスト（`changed_regions`）、ノイズ床判定（`meaningful_change`）を算出。
   - `Win32Runtime::execute_action_with_label` の前後検証に `compute_image_diff` を組み込み、`ExecutionOutcome.diff` と `VerificationStatus::Verified` の根拠に出力。
   - `screenshot` に VLM 向けオプション `format`（`png` / `jpeg`）、`quality`（10〜100）、`crop_rect`、`include_diff_overlay`（前回フレームとの差分領域をマゼンタ枠でハイライト）を追加。クロップおよび縮小後も `SnapshotMeta.capture_rect` と `image_size` の整合性を保ち、`CaptureImage` 座標の往復変換誤差 ±2px 以内を確認済み。

5. **MCP ツール拡張（31 → 35 ツール）と CLI 拡張**
   - 追加 MCP ツール: `register_cdp_endpoint`、`register_adapter`、`list_adapters`、`replay_audit_log`。
   - 既存 `screenshot` ツールに `format` / `quality` / `crop_rect` / `include_diff_overlay` を後方互換追加（JPEG 時は `mimeType: "image/jpeg"` を返却）。
   - CLI に `crunch-mouse replay --log <PATH> [--execute] [--speed <N>]` サブコマンドを追加。

---

## 2. 実測結果（Windows 11 / Release ビルド）

計測環境: Windows 11 Home (Build 26300, x64, 2 モニタ `2560x1440` + `1080x1920`, Intel Core i7-12700, 32GB RAM, RTX 3080)、`.\target\release\crunch-mouse.exe probe` 実行結果。

| 項目 | 実測値 | 備考 |
| --- | --- | --- |
| フル PNG キャプチャ（Client 領域） | `28,159 bytes` / `1.270 ms` | WGC プール温態 |
| VLM JPEG キャプチャ（`q=75, max_width=320`） | `11,088 bytes` / `1.779 ms` | **サイズ 60.6% 削減**（送信トークン・帯域圧縮） |
| 差分解析＋オーバーレイ描画＋PNG 出力 | `2.247 ms` | `diff_ratio=0.0070`, `ssim=0.9616`, `regions=1`, `meaningful=true` |
| WGC プール高速化（Phase 2 維持確認） | Cold `150.910 ms` → Warm `1.674 ms` | `90.2x` 高速化（~597.5 FPS 相当） |
| Lean 4 形式検証カーネル（Phase 3 維持確認） | `p50=0.022 ms`, `p95=0.039 ms`, `avg=0.025 ms` | 100 連続チェック、常駐 stdio プロセス |
| 4 カーソル並列動作＋オーバーレイ | `0.715 ms/frame`（~1399.5 FPS 上限）, Idle CPU `0.000%` | フォーカス奪取 `0`、対象外入力 `0` |

---

## 3. 自動テスト・静的検査結果

| コマンド | 結果 |
| --- | --- |
| `cargo clippy --workspace --all-targets -- -D warnings` | **0 warnings** |
| `cargo test --workspace` | **24 / 24 passed**（`core_tests`: 11、`mcp_e2e`: 5、`win32_integration`: 8） |
| `cargo build --release -p crunch-mouse-cli` | 成功（12.54s） |
| `.\target\release\crunch-mouse.exe probe` | 全セクション通過（`focus_steals = 0`, `out_of_target = 0`） |

Phase 4 で追加したテスト:
- `core_tests`: `phase4_image_diff_detects_changed_regions_ssim_and_noop`, `phase4_adapter_registry_matches_window_and_prioritizes_over_win32`
- `win32_integration`: `phase4_cdp_backend_e2e_against_local_mock_server`, `phase4_jsonrpc_app_adapter_blender_ipc_mock`, `phase4_vlm_jpeg_crop_diff_overlay_and_replay_visual_and_execute`
- `mcp_e2e`: `mcp_phase4_vlm_screenshot_adapters_cdp_and_replay`（および全 35 ツールスキーマ検証）

---

## 4. Linux / クロスプラットフォーム展開の実現可能性調査（Phase 4 調査報告）

現在のワークスペース構成は、`crunch-mouse-core`（純 Rust・OS 非依存）、`kernel/`（Lean 4 形式検証カーネル・OS 非依存）、`crunch-mouse-mcp`（JSON-RPC 2.0 サーバ）を Win32 実装クレート（`crunch-mouse-win32`）から完全に分離している。将来 `crunch-mouse-linux` を追加する際の技術的整理を以下にまとめる。

### 4.1 そのまま再利用できる層（変更ほぼ不要）
- **`crunch-mouse-core`**: 6 座標系変換、`SnapshotValidator`、排他/共有リソースロック、待機グラフ循環検出、人間優先割り込み、`AdapterRegistry`、`ImageDiffResult`、`ReplaySummary`、監査ログ赤塗りロジックは 100% OS 非依存。
- **`kernel/`（Lean 4 形式検証カーネル）**: Linux 上の `lake build` でそのままネイティブ実行ファイルを生成でき、7 定理の形式保証と JSON-line stdio プロトコルを共通利用できる。
- **`crunch-mouse-mcp` / CDP / `JsonRpcAppAdapter`**: TCP ループバック上の CDP と JSON-RPC Application Adapter は OS 非依存のため、`crunch-mouse-core` または共通 `crunch-mouse-net` へ移せば Windows / Linux / macOS で共用可能。

### 4.2 Linux デスクトップ環境ごとの制約比較

| 要素 | X11（Xorg） | Wayland（GNOME / KDE / Sway 等） |
| --- | --- | --- |
| ウィンドウ列挙・識別 | `EWMH` (`_NET_CLIENT_LIST`, `_NET_WM_PID`, `/proc/<pid>/stat` 起動時刻で `WindowId` 再利用防止可) | 標準プロトコルに他アプリ列挙なし。コンポジタ固有 IPC（Sway/Hyprland IPC、KWin DBus、GNOME Shell 拡張）が必要 |
| 非干渉バックグラウンド入力 | `XSendEvent`（ただし多くのツールキットが `send_event == True` を無視する制約あり）。AT-SPI2・CDP・AppAdapter が主軸 | アプリ間の直接偽装入力はセキュリティモデル上禁止。`xdg-desktop-portal` RemoteDesktop + `libei`（`EIS`）経由となるが、基本は物理入力同等のフォーカス共有になりやすく **`STRICT_ISOLATED` には AT-SPI2 / CDP / AppAdapter 優先が必須** |
| 構造化 UI ツリー・要素操作 | **AT-SPI2（D-Bus）** により GTK / Qt / Electron / Firefox の構造読み取り・Action 実行がフォーカス非奪取で可能 | **AT-SPI2（D-Bus）** が同様に利用可能（Linux における UI Automation の直接的代替） |
| ウィンドウ単位キャプチャ | `XComposite` + `XShmGetImage` で被覆ウィンドウも含めて高速取得可能 | `xdg-desktop-portal` ScreenCast + **PipeWire**（初回ユーザ承認トークン保存で再利用可能、WGC の直接的代替） |
| 透明クリックスルー・オーバーレイ | `XShape`（`ShapeInput` 空領域）+ ARGB 32bit ウィンドウ | `wlr-layer-shell`（wlroots 系）または透過サーフェス＋空の `wl_region` 入力領域（ただし GNOME Mutter では自由配置に制約あり） |
| 緊急停止ホットキー | `XGrabKey`（グローバル登録可） | `xdg-desktop-portal` GlobalShortcuts またはコンポジタ設定連携 |

### 4.3 推奨ロードマップ（Linux 対応を進める場合）
1. **ランタイム抽象化の抽出**: `crunch-mouse-win32::Win32Runtime` の上位インターフェースをトレイト `PlatformRuntime` として `crunch-mouse-core` に抽出し、`crunch-mouse-mcp` を Win32 非依存にする。同時に `cdp.rs` と `app_adapter.rs` を OS 非依存モジュールへ移設する。
2. **Linux 第 1 段階（X11 + AT-SPI2 + CDP + AppAdapter）**: `STRICT_ISOLATED` の非干渉性を最も確実に満たせる **AT-SPI2 + CDP + AppAdapter + XComposite** の組み合わせで `crunch-mouse-linux` を立ち上げる。
3. **Linux 第 2 段階（Wayland PipeWire + `libei`）**: PipeWire キャプチャと `xdg-desktop-portal` を追加し、`libei` 入力は `COOPERATIVE` / `EXCLUSIVE` モード専用（`STRICT_ISOLATED` では禁止）とすることで Windows 版と同じ安全境界を維持する。
4. **WSL からの Windows 操作（既に利用可能）**: 現行バイナリ `crunch-mouse.exe mcp` は WSL 上の Linux エージェントから stdio 経由で直接呼び出せるため、Windows ホスト上の GUI 操作は追加開発なしで動作する。
