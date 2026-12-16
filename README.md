# crunch-mouse

A standalone, Windows-native **Multi-Agent Computer Use Engine** written in Rust (MIT-licensed).

`crunch-mouse` allows multiple AI agents to observe and operate Windows applications concurrently in the background—each with an independent virtual cursor, strict window ownership, and non-interfering input backends—without moving the human's physical mouse cursor or stealing keyboard focus.

## Architecture

The workspace is structured into four crates with clean seams for Phase 2–4 extensions (multi-agent resource locks, human preemption, Lean 4 formal action kernel, CDP / app adapters, and replay):

- **`kernel/`** — Formally verified Lean 4 action kernel (`leanprover/lean4:v4.36.0`, zero `sorry`, standard axioms only):
  - Machine-checks all 7 FR-020 theorems (exclusive lock non-overlap, unauthorized denial, acyclic wait graph, stopped/paused blocking, post-release denial, `STRICT_ISOLATED` physical-input ban, valid status transitions & atomic single-owner window handoff).
  - Runs as a persistent stdio JSON-line process (`crunch-mouse-kernel.exe`) with sub-0.1ms check latency; falls back cleanly to `RustMirrorGate` when no binary is present.
- **`crates/crunch-mouse-core`** — Pure, Win32-independent domain types and state machine:
  - `WindowId` combining `(hwnd, pid, process_start_time_100ns)` to prevent HWND-reuse mis-targeting.
  - `VirtualCursor` state (`agent_id`, `cursor_id`, `target_window`, `position`, `buttons`, `dragging`, `scroll`, `visible`, `color`, `permissions`, `task_id`, `status` including `paused_by_human`, `activity_label`).
  - Six-space `CoordinateContext` (`DesktopAbsolute`, `Monitor`, `Window`, `Client`, `CaptureImage`, `Normalized`) with DPI scaling and `SnapshotValidator` for stale-screenshot rejection.
  - `OperationMode` (`STRICT_ISOLATED` default, `COOPERATIVE`, `EXCLUSIVE`).
  - Typed `ResourceManager` (FR-016/017) across all 8 resource kinds with `SharedRead`/`ExclusiveWrite` locks, wait-for graph cycle detection, process-level conflict locking, and `STRICT_ISOLATED` enforcement.
  - `HumanPreemptionTracker` (FR-018) supporting `AutoAfterIdleMs`, `ExplicitResume`, `Replan`, and `Abort` resume policies.
  - `DialogInheritancePolicy` (FR-015) with opt-in owned-dialog inheritance and strict denial for elevated/system dialogs.
  - `InputBackend` trait & `BackendSelector` that strictly forbids silent fallback to focus/cursor-stealing methods (`SendInput`) in `STRICT_ISOLATED` mode and prevents double execution when `may_have_executed` is set.
  - `VerificationStatus` (`Verified`, `Unverified`, `Failed`, `Denied`) separating event dispatch from observed state change.
  - `EngineState` enforcing exclusive window ownership, per-agent permissions, abnormal-exit/closed-window cleanup (FR-019), emergency-stop latching, structured events (FR-023), and `[REDACTED]` audit logging (FR-029).
- **`crates/crunch-mouse-win32`** — Native Windows Win32 / WinRT / COM implementation:
  - Per-Monitor V2 DPI awareness and window discovery (`window_discovery.rs`, `dpi.rs`).
  - `Win32MessageBackend` (`PostMessageW` / `SendMessageTimeoutW`, including UTF-16 `WM_CHAR` on compatible controls). Chrome has additional restrictions in `STRICT_ISOLATED` (see below).
  - `UiAutomationBackend` reads structured UI trees and detects password fields. Element actions use UI Automation patterns without calling `SetFocus`, but an application can still activate itself. Chrome element actions through this backend are blocked in `STRICT_ISOLATED`.
  - Non-interfering loopback-only `CdpBackend` (`127.0.0.1` / `localhost` / `::1`) for Chrome, Edge, VS Code, and Electron (`Input.dispatchMouseEvent`, `Input.insertText`, `Input.dispatchKeyEvent`, `Page.captureScreenshot`, `Accessibility.getFullAXTree` / `DOM.getDocument` tagged `untrusted_external_data = true`).
  - Pluggable `AppAdapter` architecture (`AdapterRegistry`, `AppAdapterBackend`) with loopback JSON-RPC 2.0 `JsonRpcAppAdapter` and `blender_ipc` preset for OpenGL/Vulkan/CAD apps.
  - Pooled Windows Graphics Capture (`WgcSessionPool` on a dedicated WinRT MTA worker for 1–30+ FPS warm captures with D3D11 hardware + WARP software fallback and `PrintWindow(PW_RENDERFULLCONTENT)` fallback), VLM-optimized JPEG/PNG + downscale + crop + diff overlay capture, pixel-level SSIM/SAD/bounding-box diff verification (`compute_image_diff`), and explicit `Minimized` / `ProtectedContent` / `Unavailable` reporting.
  - Operation history replay (`replay_audit_log`) supporting visual-only overlay playback (zero OS input) and re-verified live execution (re-checking `WindowId`, permissions, `OperationMode`, and Lean 4 kernel while skipping `[REDACTED]` secrets).
  - Non-blocking `HumanPriorityMonitor` (`GetLastInputInfo` + `GetForegroundWindow` + `GetCursorPos` polling, zero blocking input hooks) and owned dialog discovery (`discover_owned_dialogs`).
  - Click-through, non-activating virtual cursor overlay (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST`) with character PNG icon badges, task progress bars, and Z-order occlusion hiding so cursors never float over unrelated foreground windows.
  - Global emergency-stop hotkey (`RegisterHotKey`, default `Ctrl+Alt+Shift+Escape`).
  - Self-contained `TestWin32App`, `TestOwnedDialog`, and `TestOccluderWindow` for safe automated verification without touching user applications.
- **`crates/crunch-mouse-mcp`** — Model-agnostic MCP Server over stdio JSON-RPC 2.0 (plus optional loopback-only `127.0.0.1` HTTP JSON-RPC with mandatory Bearer authentication).
- **`crates/crunch-mouse-cli`** — Single `crunch-mouse` executable providing `mcp`, `probe`, `demo`, `windows`, and `replay` subcommands.

## Prebuilt Binary (Windows x64)

Download the standalone release binary from [GitHub Releases](https://github.com/balaena01/crunch-mouse/releases):

- `crunch-mouse-win32-x64.exe` — standalone native Windows x64 executable (~4.9 MB, no runtime dependencies)
- `SHA256SUMS` — SHA-256 checksums for release verification
- `SOURCE` / `LICENSE` — build provenance metadata and MIT license

Verify the downloaded binary in PowerShell:

```powershell
$expected = (Get-Content .\SHA256SUMS | Select-String 'crunch-mouse-win32-x64\.exe$').ToString().Split(' ', [System.StringSplitOptions]::RemoveEmptyEntries)[0].ToLowerInvariant()
$actual = (Get-FileHash .\crunch-mouse-win32-x64.exe -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actual -ne $expected) { throw "SHA-256 mismatch: $actual != $expected" }
"OK: $actual"
```

## Standalone Binary & Lean 4 Formal Kernel

The default GitHub Release distributes **`crunch-mouse-win32-x64.exe` alone (~4.9 MB)** rather than bundling `crunch-mouse-kernel.exe`:

- **Automatic `RustMirrorGate` fallback**: When `crunch-mouse-kernel.exe` is not present, `crunch-mouse` runs `RustMirrorGate` (`kernel_mode: "rust_mirror"`), enforcing the same 7 formally proven invariants in pure Rust with zero external dependencies.
- **Why Lean 4 is optional in releases**: A compiled Lean 4 executable statically links the Lean runtime (~112 MB, ~23× larger than `crunch-mouse.exe`). Keeping the release single-file enables fast downloads while CI continuously verifies all Lean 4 proofs (`lake build` and `lake build CrunchMouseKernel.AxiomCheck`).
- **Optional local Lean 4 kernel**: If you want live execution through the Lean 4 kernel process (`kernel_mode: "lean4"`), build `kernel/` locally (see below) and place `crunch-mouse-kernel.exe` next to `crunch-mouse.exe`, or point to it with `--kernel <path>` / `CRUNCH_MOUSE_KERNEL`.

## Build & Verify

Requirements: Windows 10/11 (x86_64), Rust (`stable-x86_64-pc-windows-msvc`), and optionally Lean 4 (`leanprover/lean4:v4.36.0`) to build the formally verified kernel binary.

```powershell
# (Optional) Build Lean 4 formally verified kernel & verify axioms (0 sorry)
Push-Location kernel
lake build
lake build CrunchMouseKernel.AxiomCheck
Pop-Location

# Lint
cargo clippy --workspace --all-targets --locked -- -D warnings

# Run all unit, Win32 integration, and MCP E2E tests
cargo test --locked --workspace

# Build optimized release binary
cargo build --release --locked -p crunch-mouse-cli
```

## CLI Usage

### 1. List operable windows

```powershell
.\target\release\crunch-mouse.exe windows
.\target\release\crunch-mouse.exe windows --json
```

### 2. Live Visual Demo (4 Concurrent Virtual Cursors + MCP Check)

Watch 4 independent colored virtual cursors operate 4 windows in a 2×2 grid simultaneously (clicks, ripples, drag trails, scrolling, UI Automation button/checkbox actions, and Japanese + English typing) while you continue moving your own mouse or typing elsewhere without losing focus:

```powershell
.\target\release\crunch-mouse.exe demo
.\target\release\crunch-mouse.exe demo --seconds 20 --agents 4
```

Press `Ctrl+Alt+Shift+Escape` (or `Ctrl+C`) at any moment to test the global emergency stop. By default, `demo` also runs a live child-process `crunch-mouse.exe mcp` stdio JSON-RPC round-trip (`--no-mcp-check` to skip).

### 3. Run Phase 0 empirical probe

Verifies virtual cursor overlay latency/idle CPU, `PostMessageW` background input (including Japanese UTF-16), UI Automation, WGC occluded capture, stale-snapshot rejection, non-interference counts, and read-only live app probes:

```powershell
.\target\release\crunch-mouse.exe probe
.\target\release\crunch-mouse.exe probe --json
```

See [docs/phase0-report.md](docs/phase0-report.md), [docs/phase2-report.md](docs/phase2-report.md), [docs/phase3-report.md](docs/phase3-report.md), and [docs/phase4-report.md](docs/phase4-report.md) for measured results on Windows 11, formal Lean 4 proofs, VLM/diff benchmarks, and Linux feasibility analysis.

### 4. Replay Recorded Audit Logs (Visual & Live Execute)

```powershell
# Visual-only replay on transparent overlay (default, zero OS input dispatched)
.\target\release\crunch-mouse.exe replay --log .\audit.jsonl --speed 2.0

# Re-verified live execute replay (re-checks WindowId, permissions, mode, Lean 4 kernel; skips [REDACTED] secrets)
.\target\release\crunch-mouse.exe replay --log .\audit.jsonl --execute
```

### 5. Run as an MCP Server (Windows & WSL)

`crunch-mouse mcp` speaks standard newline-delimited MCP JSON-RPC 2.0 on `stdin`/`stdout` (logs go strictly to `stderr`).

**From Windows MCP clients:**

```json
{
  "mcpServers": {
    "crunch-mouse": {
      "command": "C:\\path\\to\\crunch-mouse.exe",
      "args": ["mcp"]
    }
  }
}
```

**From WSL (Linux AI agents calling the Windows engine directly):**

```json
{
  "mcpServers": {
    "crunch-mouse": {
      "command": "/mnt/c/path/to/crunch-mouse.exe",
      "args": ["mcp"]
    }
  }
}
```

**Optional JSONL audit log & loopback HTTP JSON-RPC (disabled by default):**

```powershell
$env:CRUNCH_MOUSE_TOKEN = "replace-with-strong-random-token"
.\target\release\crunch-mouse.exe mcp --http-port 49390 --audit-log .\audit.jsonl
```

Binds strictly to `127.0.0.1` and requires `Authorization: Bearer <token>` on every request. On stdio client disconnect (EOF), all cursors, locks, and held inputs owned by that session are automatically cleaned up.

### Background Chrome on Windows (STRICT_ISOLATED)

Ordinary Chrome supports observation and background pointer moves where available. Native button, wheel, keyboard and UI Automation element actions are blocked before dispatch because Chrome can activate another window or misroute input. Human input takes priority. Leave the target in the background and stop on intervention. Never retry a click just because a screenshot is unchanged.

1. Start two dedicated Chrome processes before Mouse. Give each a different empty `--user-data-dir`, `--remote-debugging-address=127.0.0.1` and a distinct `--remote-debugging-port` (for example 9223 and 9224). Keep personal data out of debug profiles. For identical page titles, use one target page per process.
2. Set `CRUNCH_MOUSE_CHROME_CDP_PORTS=9223,9224` in the Windows MCP client's launch environment. Start one `crunch-mouse mcp --kernel kernel/.lake/build/bin/crunch-mouse-kernel.exe`. Check `get_kernel_status`, `get_state` (including the stop hotkey) and `list_adapters`. Unavailable ports are skipped at startup. A replacement process needs fresh registration at the next launch.
3. To reproduce locally, open the same offline test page with a click counter and scrollable content in both profiles. Keep a third window active. Use distinct agent IDs to `assign_window` by window ID, then `screenshot` each client. Send concurrent clicks at different points using each agent's cursor, `coord_space="capture_image"` and its own `snapshot_id`. Capture again before each new click or scroll. Check page counters, scroll distances and keyboard focus. Always `unassign_window` in cleanup and check that ownership and locks are clear.

## Exposed MCP Tools (Phase 1–4 — 35 Tools)

| Tool | Purpose |
| --- | --- |
| `list_windows` | Enumerate operable windows with unique `WindowId` and inferred backends (compact by default; `verbose: true` for full metadata) |
| `get_capabilities` | Query backend capabilities and isolation mode |
| `create_cursor` / `destroy_cursor` | Create (optionally character-branded with PNG icon & progress) and destroy virtual cursors |
| `acquire_window` / `release_window` | Acquire/release exclusive operational ownership of a window (optional `lock_process`) |
| `screenshot` | Pooled WGC or CDP capture (PNG/JPEG, `quality`, `max_width`/`max_height`, `crop_rect`, `grid`/`grid_step` edge ticks, `include_diff_overlay`) + `SnapshotMeta` & `diff` |
| `get_ui_tree` | Read structured UI Automation or CDP AX/DOM element tree (compact by default; `compact: false` for full bounds/patterns; tagged untrusted external data) |
| `move` / `click` / `drag` / `scroll` | Non-interfering mouse actions across any coordinate space with smooth `duration_ms`, `wait_after_ms`, stale-snapshot & SSIM/pixel-diff verification |
| `type_text` / `press_key` | Non-interfering Unicode text and key delivery (auto-redacted on sensitive / password fields) |
| `invoke_element` | Direct UI Automation / CDP / AppAdapter element action (`invoke`, `set_value`, `toggle`, `expand`, `collapse`, `scroll`, `select`; reports UWP `focus_warning` when needed) |
| `get_state` | Inspect mode, kernel mode, emergency stop latch, cursors, window owners, locks, and human-paused agents |
| `pause` / `resume` | Pause and resume a specific agent |
| `emergency_stop` | Immediately latch global stop and release held virtual mouse/key states |
| `acquire_resource` / `release_resource` / `get_locks` | Typed multi-agent resource locking (`shared_read` / `exclusive_write`, cycle detection, `STRICT_ISOLATED` guard) |
| `list_dialogs` | Discover owned dialogs/popups and report elevation / inheritance eligibility |
| `set_resume_policy` | Configure human-intervention resume policy (`auto_after_idle_ms`, `explicit_resume`, `replan`, `abort`) |
| `get_events` / `get_audit_log` | Read structured FR-023 events and `[REDACTED]` FR-029 audit entries |
| `assign_window` / `unassign_window` | GM/coordinator window assignment with task ID, allowed ops, and character cursor branding |
| `handoff_window` | Atomic single-owner window & task handoff between agents validated by the Lean 4 kernel |
| `update_task_progress` | Update `task_id`, `progress` (`0..=100`), and `activity_label` on the live overlay |
| `get_kernel_status` | Inspect active kernel mode (`lean4` / `rust_mirror`), latency, proven theorems, and proof/OS boundaries |
| `register_cdp_endpoint` | Register a loopback-only (`127.0.0.1` / `localhost` / `::1`) CDP endpoint for Chrome/Edge/VS Code/Electron |
| `register_adapter` / `list_adapters` | Register (`blender_ipc` preset or custom loopback JSON-RPC 2.0) and list application adapters & CDP endpoints |
| `replay_audit_log` | Replay a JSONL audit log visually (zero OS input) or in re-verified live execute mode (skipping `[REDACTED]` secrets) |

## Security Model

- **`STRICT_ISOLATED` by default**: Never steals focus, moves the physical mouse, or falls back silently to `SendInput`.
- **Ownership & permissions enforced by the engine**: Agents cannot operate on unacquired windows or denied sensitive processes (`consent.exe`, `credentialuibroker.exe`, `lsass.exe`).
- **Untrusted screen data**: Window titles, UI Automation text, and screenshots are explicitly tagged `untrusted_external_data: true` and never influence engine permissions.
- **No OS/UAC bypass**: Never attempts to circumvent UAC secure desktop or UIPI boundaries.
- **Emergency stop**: Use the `emergency_stop` MCP tool. The global `Ctrl+Alt+Shift+Escape` hotkey is available only when `get_state` reports `hotkey_registered: true` for that instance.

## License

MIT — see [LICENSE](LICENSE).
