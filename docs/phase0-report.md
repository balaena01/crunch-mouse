# Phase 0 技術検証レポート（実測結果・Windows制約・互換性マトリクス）

## 1. 計測環境と計測方法

要件定義書（セクション13）に従い、AI推論時間は含めずエンジン単体の処理時間・非干渉性を計測した。

### 計測環境

| 項目 | 実測環境 |
| --- | --- |
| OS | Microsoft Windows 11 Home 10.0.26300 (Build 26300, x64) |
| CPU | 12th Gen Intel Core i7-12700 (12コア / 20論理スレッド) |
| メモリ | 32,548 MB |
| GPU | NVIDIA GeForce RTX 3080 / Intel UHD Graphics 770（※エンジンはWARPフォールバックによりGPU非必須） |
| ディスプレイ構成 | マルチモニター2台：`\\.\DISPLAY1` 2560×1440 (0,0, Primary, 96 DPI)、`\\.\DISPLAY5` 1080×1920 (2560,0, 96 DPI) |
| ツールチェーン | `rustc 1.100.1` / `cargo 1.100.1` (`stable-x86_64-pc-windows-msvc`) |
| ビルドプロファイル | `cargo build --release -p crunch-mouse-cli`（最適化あり） |
| 計測コマンド | `.\target\release\crunch-mouse.exe probe --json` |

### 計測方法

- **テスト対象の分離**: ユーザーの稼働中アプリに一切干渉しないよう、プローブプロセス自身が生成した独立Win32テストウィンドウ（`TestWin32App`、非アクティブ表示 `SW_SHOWNOACTIVATE`）および遮蔽検証用ウィンドウ（`TestOccluderWindow`）のみを書き込み・操作対象とした。
- **非干渉性監視**: 各フェーズ実行中、別スレッドで `GetCursorPos` および `GetForegroundWindow` を 2ms 間隔でポーリングし、物理カーソル座標の変化回数とフォアグラウンドウィンドウの変化回数をカウントした。
- **アイドル時CPU**: オーバーレイスレッド待機状態で `GetProcessTimes`（カーネル時間＋ユーザー時間）を 1.0 秒間計測し、論理スレッド数（20）で正規化してプロセスCPU使用率（%）を算出した。
- **既存アプリの互換性調査**: 現在稼働中のアプリ（Notepad / Explorer / Chrome 等）に対しては、`EnumWindows`・`GetWindowInfo`・UI Automation の読み取り専用ツリー取得（depth=2）のみを実施し、入力送信やフォーカス変更は一切行っていない。

---

## 2. Phase 0 実測結果サマリー

全項目で **物理カーソル干渉 0件・フォーカス奪取 0件・対象外入力 0件**（`STRICT_ISOLATED` モード）を達成した。

| 検証項目 | 目標（要件13節） | 実測値 | 判定 |
| --- | --- | --- | --- |
| 仮想カーソル同時生成 | 初期4体以上 | 4体同時生成・描画（`cur-0`〜`cur-3`） | 達成 |
| 仮想カーソル描画時間 | 60 FPS（16.67ms/frame以下） | 平均 **0.170 ms** / P95 **0.318 ms** / 最大 **2.366 ms** | 達成 |
| アイドル時CPU使用率 | 1%以下 | **0.156%**（別試行で 0.000%〜0.156%） | 達成 |
| 遮蔽時の仮想カーソル非表示 | 前面ウィンドウ上に誤表示しない | `occluded_hidden_verified = true` | 達成 |
| ローカル入力配送遅延（PostMessage） | P95 50ms以下 | P50 **0.051 ms** / P95 **0.358 ms** / 最大 **14.150 ms**（6ステップドラッグ含む） | 達成 |
| 日本語・Unicode入力（WM_CHAR） | 日本語・英語・Unicode対応 | `"Hello crunch-mouse こんにちは世界 2026!"` 完全一致 | 達成 |
| UI Automation（ツリー取得・直接操作） | 非干渉で実行 | ツリー取得 **29.281 ms**（10要素）、Invoke **7.090 ms**、Toggle **9.669 ms**、Value **5.799 ms** | 達成 |
| ウィンドウキャプチャ（WGC） | 遮蔽下でも取得・最小化は明示エラー | 通常 `wgc_hw` **205.541 ms** / 遮蔽下 `wgc_hw` **179.050 ms**（対象ピクセル確認済）/ 最小化 `Minimized` | 達成 |
| 古いスクリーンショットの誤クリック防止 | 移動・リサイズ後に拒否 | `stale_snapshot_rejected = true`（`window resized from 440x360 to 480x390`） | 達成 |
| 緊急停止ホットキー登録 | グローバルホットキー登録 | `Ctrl+Alt+Shift+Escape` 登録成功（`hotkey_registered = true`） | 達成 |
| 物理カーソルへの干渉 | `STRICT_ISOLATED` 時 0件 | **0件** | 達成 |
| フォーカス奪取 | `STRICT_ISOLATED` 時 0件 | **0件** | 達成 |
| 操作対象外への入力 | 0件 | **0件** | 達成 |

---

## 3. 項目別の詳細結果

### 3.1 仮想カーソルオーバーレイ（FR-001〜FR-003）

- 実装方式: カーソル単位の軽量レイヤードウィンドウ（300×110px、`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`、`WM_MOUSEACTIVATE => MA_NOACTIVATE`、`WM_NCHITTEST => HTTRANSPARENT`）をソフトウェアRGBA合成＋`UpdateLayeredWindow(ULW_ALPHA)`で描画。
- 実測値（4カーソル同時存在・184フレーム描画）:
  - 平均描画時間: **0.170 ms**（理論上限約 5,895 FPS、60 FPS の 16.67ms 予算に対して約50倍以上の余裕）
  - P95描画時間: **0.318 ms** / 最大描画時間: **2.366 ms**
  - アイドル時CPU: **0.156%**（イベント駆動待機＋クリック波紋アニメーション終了後は再描画停止）
  - 遮蔽判定: `GetWindow(target, GW_HWNDPREV)` によるZオーダー走査で対象ウィンドウが別ウィンドウに覆われていることを検出し、オーバーレイを自動非表示（`occluded_hidden_verified = true`）。
  - 干渉: 物理カーソル変化 **0件**、フォーカス変化 **0件**。

### 3.2 `PostMessageW` によるバックグラウンド入力（FR-004 / FR-008）

- 計測対象: 46回のバックグラウンド操作（左クリック40回、右クリック1回、ダブルクリック1回、6ステップドラッグ1回、垂直/水平ホイール1回、ASCII+日本語UTF-16テキスト入力1回、`Enter` キー1回）。
- 実測値:
  - 配送遅延: P50 **0.051 ms** / P95 **0.358 ms** / 最大 **14.150 ms**（6ステップ×2msペーシングのドラッグ）
  - 到達確認: 左クリック 42回（ダブルクリック内訳含む）、右クリック 1回、ダブルクリック 1回、ドラッグ 1回、スクロール `(dx=+120, dy=-240)`、`Enter` 改行反映、`Edit` コントロール文字列 `"Hello crunch-mouse こんにちは世界 2026!\r\n"` 完全一致。
  - 干渉: 物理カーソル変化 **0件**、フォーカス変化 **0件**。

### 3.3 UI Automation（FR-005 / FR-011）

- COM `IUIAutomation`（`COINIT_MULTITHREADED`、`SetFocus` は一切呼び出さない）で以下を実行・検証:
  - 構造化UIツリー取得（depth=4）: **29.281 ms**（10要素、`untrusted_external_data = true` タグ付与）
  - `InvokePattern`（`Invoke Target` ボタン）: **7.090 ms**、テストアプリ側クリックカウンタ増加確認済
  - `TogglePattern`（`Check Target` チェックボックス）: **9.669 ms**、トグル状態変化確認済
  - `ValuePattern.SetValue("UIA日本語ValuePattern")`（`Edit` コントロール）: **5.799 ms**、読み戻し完全一致
  - 干渉: 物理カーソル変化 **0件**、フォーカス変化 **0件**。

### 3.4 ウィンドウキャプチャ・座標変換・古いスナップショット検出（FR-009 / FR-010）

- **通常キャプチャ**: `wgc_hw`（Windows Graphics Capture + D3D11、GPU非搭載時は `D3D_DRIVER_TYPE_WARP` に自動フォールバック、さらに `PrintWindow(PW_RENDERFULLCONTENT)` フォールバックを実装）。初回セッション生成＋PNGエンコード込みで **205.541 ms**（23,101 bytes）。
  - ※1ショットごとにWGCセッションを生成しているため約180〜205msかかっている。Phase 2以降でウィンドウ単位に `GraphicsCaptureSession` をプール保持すれば、1〜30 FPS の連続取得（フレームあたり数ms）へ容易に高速化できる。
- **遮蔽下キャプチャ**: `TestOccluderWindow`（緑色塗潰し）を `TestWin32App`（オレンジ色キャンバス）の真上に最前面配置した状態で `TestWin32App` をキャプチャ。`wgc_hw`（**179.050 ms**）で遮蔽ウィンドウではなく対象ウィンドウのオレンジ色キャンバス領域を正常取得（`occluded_captured_target_not_occluder = true`）。
- **最小化時の明示エラー**: `TestWin32App` を最小化後にキャプチャを実行し、黒画像ではなく明示的に `CaptureStatus::Minimized` を返却することを確認。
- **古いスナップショット拒否**: キャプチャ後にウィンドウを `(120,120,440x360)` から `(160,150,480x390)` へ移動・リサイズし、旧 `snapshot_id` による正規化座標変換を実行。`CoreError::StaleSnapshot`（`window resized from 440x360 to 480x390`）で確実に拒否された。

---

## 4. アプリ互換性マトリクス（Phase 0 調査結果）

稼働中ユーザーアプリには読み取り専用プローブのみ実施し、書き込み確認は自前生成のWin32テストアプリのみで実施した。未起動アプリはWindows APIの既知制約に基づく評価を明記する。

| アプリ / 種別 | 本機プローブ状況 | UIAツリー取得（depth=2） | 非干渉入力（PostMessage） | UIA直接操作（Invoke/Value） | WGC遮蔽キャプチャ | 備考・推奨バックエンド |
| --- | --- | --- | --- | --- | --- | --- |
| **Win32テストアプリ** (`crunch-mouse.exe`, `CrunchMouseTestAppClass`) | **実測済（読取＋書込）** | OK（9要素 / 15.06ms） | **完全対応**（クリック・ドラッグ・スクロール・日本語`WM_CHAR`確認済） | **完全対応**（Invoke / Toggle / Value 確認済） | **対応**（`wgc_hw` 遮蔽下OK） | `Win32Message` + `UiAutomation` |
| **Windows Notepad** (`Notepad.exe`, `Notepad`) | **実測済（読取専用）** | OK（14要素 / 25.50ms） | 部分対応（Windows 11版はWinUI/RichEdit層のためタブUI等は制限あり） | 対応見込み（メニュー/タブ/エディット要素がUIA公開） | 対応（DWM管理ウィンドウ） | `UiAutomation` 優先 + `Win32Message` |
| **Windows Explorer** (`explorer.exe`, `CabinetWClass`) | **実測済（読取専用）** | OK（19要素 / 41.44ms） | 部分対応（ツリービュー・リスト項目はフォーカス依存あり） | 対応（ナビゲーション・ツールバー・リスト項目はUIA公開） | 対応 | `UiAutomation` 優先 |
| **Chrome** (`chrome.exe`, `Chrome_WidgetWin_1`) | **実測済（読取専用）** | OK（9要素 / 28.24ms、DOM完全展開にはアクセシビリティ有効化が必要） | 制限大（Chromiumは非アクティブ時の`WM_CHAR`/Webコンテンツクリックを無視する場合あり） | 部分対応（タブ/アドレスバー等はUIA可、Web DOMは重い） | 対応（DRM保護タブは `ProtectedContent`） | **Phase 4で `CDP` バックエンド推奨** |
| **Edge** (`msedge.exe`, `Chrome_WidgetWin_1`) | 本機未起動（Chromeと同系統） | Chromium系と同様 | Chromium系と同様（制限大） | Chromium系と同様 | 対応（DRMタブは `ProtectedContent`） | **Phase 4で `CDP` バックエンド推奨** |
| **VS Code** (`Code.exe`, Electron) | 本機未起動（Electron/Chromium系） | アクセシビリティモード時に対応 | 制限大（Chromiumレンダラー） | 部分対応 | 対応 | **Phase 4で `CDP` / App Adapter推奨** |
| **WPF アプリ** | 本機未起動（アーキテクチャ評価） | 高互換（WPF標準で充実したUIAプロバイダを提供） | 制限あり（子HWNDを持たないため座標メッセージのルーティングに制約） | **高互換**（Invoke/Value/Toggle/Selection） | 対応 | `UiAutomation` 優先 |
| **WinUI 3 アプリ** | 本機未起動（アーキテクチャ評価） | 高互換（XAML UIAツリー公開） | 制限あり（CoreWindow/InputSite経由のため非アクティブ`PostMessage`が届かない操作あり） | **高互換** | 対応 | `UiAutomation` 優先 |
| **Blender** (`blender.exe`, OpenGL/Vulkan独自UI) | 本機未起動（アーキテクチャ評価） | 不可〜極小（標準UIA要素を公開しない独自描画UI） | 制限大（ビューポート操作はフォーカス・キー状態依存が強い） | 不可 | 対応（DWM合成経由） | **Phase 4でPython/IPCベースの `AppAdapter` 推奨** |

---

## 5. Phase 0 で明確になった Windows の技術的制約

1. **UIPI（User Interface Privilege Isolation）**: 非昇格プロセスから管理者権限（昇格）ウィンドウへの `PostMessageW` はOSによりブロックされる。`WindowInfo.is_elevated` を取得し、非対応として明示報告する（UAC回避は一切行わない：FR-028）。
2. **最小化ウィンドウのキャプチャ不可**: DWMは最小化ウィンドウのサーフェス更新を停止する。黒画像を返さず `IsIconic` 検出により `CaptureStatus::Minimized` を明示返却する設計が必須。
3. **保護コンテンツ（DRM / `WDA_EXCLUDEFROMCAPTURE`）**: OSがキャプチャを禁止しているウィンドウは `GetWindowDisplayAffinity` で事前検出し、`CaptureStatus::ProtectedContent` を明示返却する。
4. **Win32 `ShowWindow` のフォーカス挙動**: テスト検証で、`SW_MINIMIZE` や最小化状態からの `ShowWindow(SW_SHOWNOACTIVATE)` がWindowsのウィンドウマネージャ側で1〜2回のフォーカス遷移を起こすことを確認した。エンジン本体はウィンドウ最小化・復元を行わないため、`STRICT_ISOLATED` 下での入力・描画・UIA・キャプチャのフォーカス奪取は **0件** を維持できる。
5. **Chromium / Electron / 独自描画アプリ（Blender等）の非干渉入力限界**: `PostMessageW` のみではWeb DOMやOpenGL独自UIのバックグラウンド操作を完全保証できない。`STRICT_ISOLATED` では `SendInput` への無断フォールバックを禁止し、Phase 4 で `CDP` および `AppAdapter` を追加する設計の妥当性が確認できた。
6. **WGC の単発キャプチャ遅延**: 1フレーム取得のたびに `Direct3D11CaptureFramePool` と `GraphicsCaptureSession` を生成すると 180〜210ms かかる。Phase 1 の静止画キャプチャには十分だが、Phase 2以降の 1〜30 FPS 連続監視ではウィンドウ単位のセッションキャッシュが有効。
