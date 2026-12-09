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
  - Non-interfering `Win32MessageBackend` (`PostMessageW` / `SendMessageTimeoutW`, including UTF-16 `WM_CHAR` for ASCII & Japanese Unicode).
  - Non-interfering `UiAutomationBackend` (`IUIAutomation` structured UI tree, `IsPassword` detection, and `Invoke`/`Value`/`Toggle`/`ExpandCollapse`/`Scroll`/`SelectionItem` patterns without `SetFocus`).
  - Pooled Windows Graphics Capture (`WgcSessionPool` on a dedicated WinRT MTA worker for 1–30+ FPS warm captures with D3D11 hardware + WARP software fallback and `PrintWindow(PW_RENDERFULLCONTENT)` fallback), plus fast pixel-ROI + UIA before/after outcome verification and explicit `Minimized` / `ProtectedContent` / `Unavailable` reporting.
  - Non-blocking `HumanPriorityMonitor` (`GetLastInputInfo` + `GetForegroundWindow` + `GetCursorPos` polling, zero blocking input hooks) and owned dialog discovery (`discover_owned_dialogs`).
  - Click-through, non-activating virtual cursor overlay (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST`) with Z-order occlusion hiding so cursors never float over unrelated foreground windows.
  - Global emergency-stop hotkey (`RegisterHotKey`, default `Ctrl+Alt+Shift+Escape`).
  - Self-contained `TestWin32App`, `TestOwnedDialog`, and `TestOccluderWindow` for safe automated verification without touching user applications.
- **`crates/crunch-mouse-mcp`** — Model-agnostic MCP Server over stdio JSON-RPC 2.0 (plus optional loopback-only `127.0.0.1` HTTP JSON-RPC with mandatory Bearer authentication).
- **`crates/crunch-mouse-cli`** — Single `crunch-mouse` executable providing `mcp`, `probe`, and `windows` subcommands.

## Build & Verify

Requirements: Windows 10/11 (x86_64), Rust (`stable-x86_64-pc-windows-msvc`), and optionally Lean 4 (`leanprover/lean4:v4.36.0`) to build the formally verified kernel binary.

```powershell
# (Optional) Build Lean 4 formally verified kernel & verify axioms (0 sorry)
Push-Location kernel
lake build
lake build CrunchMouseKernel.AxiomCheck
Pop-Location

# Lint
cargo clippy --workspace --all-targets -- -D warnings

# Run all unit, Win32 integration, and MCP E2E tests
cargo test --workspace

# Build optimized release binary
cargo build --release -p crunch-mouse-cli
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

See [docs/phase0-report.md](docs/phase0-report.md), [docs/phase2-report.md](docs/phase2-report.md), and [docs/phase3-report.md](docs/phase3-report.md) for measured results on Windows 11, formal Lean 4 proofs, and the compatibility matrix.

### 4. Run as an MCP Server (Windows & WSL)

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

## Exposed MCP Tools (Phase 1 + Phase 2 + Phase 3 — 31 Tools)

| Tool | Purpose |
| --- | --- |
| `list_windows` | Enumerate operable windows with unique `WindowId` and inferred backends |
| `get_capabilities` | Query backend capabilities and isolation mode |
| `create_cursor` / `destroy_cursor` | Create (optionally character-branded with PNG icon & progress) and destroy virtual cursors |
| `acquire_window` / `release_window` | Acquire/release exclusive operational ownership of a window (optional `lock_process`) |
| `screenshot` | Pooled WGC capture of window/client/sub-rect/UI element/monitor/desktop PNG + `SnapshotMeta` |
| `get_ui_tree` | Read structured UI Automation element tree (tagged untrusted external data) |
| `move` / `click` / `drag` / `scroll` | Non-interfering mouse actions across any coordinate space with stale-snapshot & outcome checks |
| `type_text` / `press_key` | Non-interfering Unicode text and key delivery (auto-redacted on sensitive / password fields) |
| `invoke_element` | Direct UI Automation pattern execution (`invoke`, `set_value`, `toggle`, `expand`, `collapse`, `scroll`, `select`) |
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

## Security Model

- **`STRICT_ISOLATED` by default**: Never steals focus, moves the physical mouse, or falls back silently to `SendInput`.
- **Ownership & permissions enforced by the engine**: Agents cannot operate on unacquired windows or denied sensitive processes (`consent.exe`, `credentialuibroker.exe`, `lsass.exe`).
- **Untrusted screen data**: Window titles, UI Automation text, and screenshots are explicitly tagged `untrusted_external_data: true` and never influence engine permissions.
- **No OS/UAC bypass**: Never attempts to circumvent UAC secure desktop or UIPI boundaries.
- **Emergency stop**: Global hotkey `Ctrl+Alt+Shift+Escape` plus the `emergency_stop` MCP tool immediately halt all operations.

## License

MIT — see [LICENSE](LICENSE).
