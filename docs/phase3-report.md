# Phase 3A 実装・検証レポート（Lean 4 操作カーネル・キャラクター仮想カーソル・GM割り当て・アトミック引き継ぎ）

## 1. Lean 4 形式検証済み操作カーネル（`kernel/`, FR-020）

ツールチェーン `leanprover/lean4:v4.36.0` 上で純粋状態機械 (`kernel/CrunchMouseKernel/Model.lean`)、証明 (`Proofs.lean`)、公理検証 (`AxiomCheck.lean`)、常駐 stdio JSON サーバー (`Main.lean`) を実装し、`kernel/.lake/build/bin/crunch-mouse-kernel.exe` を生成した。

### 証明済み定理一覧（`sorry` 0件・独自公理 0件）

`lake build CrunchMouseKernel.AxiomCheck` の `#print axioms` により、以下 7 要件（13 定理）すべてが Lean 標準公理 **`[propext, Classical.choice, Quot.sound]` のみ**に依存し、`sorryAx` を一切含まないことを確認した。

| FR-020 証明対象 | 定理名（`CrunchMouseKernel.*`） | 保証内容 |
| --- | --- | --- |
| 1. 排他資源の重複取得禁止 | `no_double_exclusive_acquire` | すべての受理遷移（取得・割り当て・引き継ぎ・解放・緊急停止）で排他不変条件 `ExclusiveInvariant` を保存 |
| 2. 無権限要求の拒否 | `unauthorized_execute_rejected` / `unauthorized_acquire_rejected` | ウィンドウ・資源権限を持たないエージェントの実行・取得は受理されない |
| 3. 循環依存の禁止 | `acyclic_wait_graph_register` / `acyclic_wait_graph_acquire` | 待機グラフに閉路を作る待機登録・資源取得は常に拒否 |
| 4. 停止エージェントの拒否 | `stopped_agent_execute_rejected` / `stopped_agent_acquire_rejected` | `paused` / `pausedByHuman` / `stopped` / `emergencyStopped` または全体緊急停止中は実行・取得を拒否 |
| 5. 解放済み資源の使用禁止 | `released_resource_rejected` / `execute_after_release_rejected` | 未保持または `releaseResource` 直後のウィンドウ操作は必ず拒否 |
| 6. `STRICT_ISOLATED` 物理入力禁止 | `strict_isolated_no_physical_input` / `strict_isolated_no_physical_action` | `STRICT_ISOLATED` では `physicalInput` / `foregroundFocus` / `clipboard` の取得および物理入力アクションを拒否 |
| 7. 状態遷移規則とアトミック引き継ぎ | `valid_agent_transition` / `atomic_handoff_preserves_single_owner` | 定義済み遷移表のみ受理。`handoffWindow` は元所有者の権利喪失と新所有者の単独排他所有を1ステップで同時成立 |

### 形式証明の保証範囲と OS / 外部アプリ依存境界

| 領域 | 境界の内容 |
| --- | --- |
| **Lean 4 カーネルが形式証明で保証する範囲** | 排他ロック非重複、権限外要求拒否、循環待ち拒否、停止・緊急停止時拒否、解放済み資源の再利用拒否、`STRICT_ISOLATED` での共有物理資源取得禁止、正当な状態遷移とアトミック引き継ぎの単一所有性 |
| **OS・外部アプリに依存する実行時境界** | `PostMessageW` / UI Automation の対象アプリ内部での応答、UIPI（管理者昇格ウィンドウ境界）・UAC セキュアデスクトップ制約、DWM / WGC の描画サーフェス・DRM保護、外部アプリ固有のUIフレームワークやIME挙動 |

---

## 2. Rust ブリッジ・キャラクターカーソル・GM連携機能

- **常駐 Lean 4 カーネルブリッジ** (`crates/crunch-mouse-core/src/kernel.rs`, `crates/crunch-mouse-win32/src/lean_kernel.rs`): `--kernel` / `CRUNCH_MOUSE_KERNEL` / 兄弟・ワークスペース自動探索で `crunch-mouse-kernel.exe` を常駐起動し、全状態変更・操作実行・割り当て・引き継ぎ・緊急停止を Win32 API 呼び出し前にゲートする。バイナリ不在時は同一規則の `RustMirrorGate` へ自動フォールバックし、`get_state` / `get_kernel_status` / 監査ログに `kernel_mode`（`lean4` または `rust_mirror`）を明示記録する。
- **キャラクター付き仮想カーソル** (`cursor.rs`, `overlay.rs`): `character_id` / `character_name` / `icon_path`（PNGアイコン） / `task_id` / `task_progress`（0〜100%）を保持。オーバーレイ側で PNG を 24×24 円形バッジに縮小キャッシュして描画（未指定・読込失敗時はイニシャル丸バッジへ安全フォールバック）し、ピル下部に進捗バーを表示する。
- **Phase 3 MCP ツール（既存26ツール完全互換＋5ツール追加＝計31ツール）**: `assign_window`、`unassign_window`、`handoff_window`、`update_task_progress`、`get_kernel_status` を追加。

---

## 3. Phase 3 実測結果（`.\target\release\crunch-mouse.exe probe --json`）

計測環境: Windows 11 Home Build 26300 (x64) / Intel Core i7-12700 / `leanprover/lean4:v4.36.0` / `rustc 1.100.1`（releaseビルド）。

| 計測項目 | 実測値 | 評価 |
| --- | --- | --- |
| アクティブカーネルモード | **`Lean4`**（`crunch-mouse-kernel.exe` 常駐stdio IPC） | 正常接続 |
| Lean 4 カーネル判定遅延（100回連続） | P50 **0.021 ms** / P95 **0.055 ms** / 平均 **0.029 ms** | 1ms未満（実用上ゼロオーバーヘッド） |
| キャラクター PNG バッジ＋進捗バー描画 | 平均 **0.771 ms/frame**、フォーカス奪取 **0件** | 60 FPS（16.67ms予算）を20倍以上の余裕で達成 |
| アトミック引き継ぎ（`p3-alice` → `p3-bob`） | 旧エージェント即拒否 `true` / 新エージェント即成功 `true` | 隙間ゼロで所有権移転確認 |
| 全フェーズ合計の非干渉性 | 物理カーソル変化 **0件** / フォーカス奪取 **0件** / 対象外入力 **0件** | `STRICT_ISOLATED` 維持 |

---

## 4. テスト・ビルド結果

- `lake build`（`kernel/`）: **14 jobs 成功（警告0・`sorry` 0）**
- `lake build CrunchMouseKernel.AxiomCheck`: **7 jobs 成功（全13定理が標準3公理のみ）**
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS（警告 0件）**
- `cargo test --workspace`: **18/18 PASS**
  - `crunch-mouse-core` (`core_tests.rs`): **9 passed**
  - `crunch-mouse-mcp` (`mcp_e2e.rs`): **4 passed**（全31ツール、`get_kernel_status`、`assign_window` → `update_task_progress` → `handoff_window` → `unassign_window` 含む）
  - `crunch-mouse-win32` (`win32_integration.rs`): **5 passed**（実 Lean 4 カーネルの7禁止ケース全拒否、PNGバッジ描画＋押下中ボタン解放込みアトミック引き継ぎ含む）
