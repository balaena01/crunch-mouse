use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    CursorColor, ElementAction, InputAction, MouseButton, OperationMode, WindowId,
};
use crunch_mouse_win32::{
    clear_ctrl_c_handler, get_foreground_hwnd, get_physical_cursor_pos, install_ctrl_c_handler,
    list_monitors, RuntimeConfig, TestWin32App, Win32Runtime,
};
use serde_json::{json, Value};

const AGENT_SPECS: [(&str, &str, &str); 4] = [
    ("Agent-1", "#FF5252", "Click button"),
    ("Agent-2", "#40C4FF", "Drag path"),
    ("Agent-3", "#69F0AE", "Type Japanese"),
    ("Agent-4", "#FFD740", "Scroll canvas"),
];

const DEMO_PHRASES: [&str; 4] = [
    "Agent-1: こんにちは! Click & UIA ",
    "Agent-2: ドラッグ操作テスト OK ",
    "Agent-3: 日本語+English 並列入力 ",
    "Agent-4: スクロール非干渉デモ 2026 ",
];

struct DemoMonitor {
    stop: Arc<AtomicBool>,
    human_cursor_moves: Arc<AtomicU64>,
    user_focus_changes: Arc<AtomicU64>,
    demo_focus_steals: Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
}

struct DemoMonitorResult {
    human_cursor_moves: u64,
    user_focus_changes: u64,
    demo_focus_steals: u64,
}

impl DemoMonitor {
    fn start(demo_hwnds: HashSet<u64>, runtime: Arc<Win32Runtime>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let human_cursor_moves = Arc::new(AtomicU64::new(0));
        let user_focus_changes = Arc::new(AtomicU64::new(0));
        let demo_focus_steals = Arc::new(AtomicU64::new(0));

        let stop_c = Arc::clone(&stop);
        let hcm_c = Arc::clone(&human_cursor_moves);
        let ufc_c = Arc::clone(&user_focus_changes);
        let dfs_c = Arc::clone(&demo_focus_steals);

        let initial_pos = get_physical_cursor_pos();
        let initial_fg = get_foreground_hwnd();

        let handle = thread::spawn(move || {
            let mut last_pos = initial_pos;
            let mut last_fg = initial_fg;
            while !stop_c.load(Ordering::Relaxed) {
                let pos = get_physical_cursor_pos();
                if pos != last_pos {
                    hcm_c.fetch_add(1, Ordering::Relaxed);
                    last_pos = pos;
                }
                let fg = get_foreground_hwnd();
                if fg != last_fg {
                    let overlay_hwnds = runtime.overlay_hwnds();
                    if demo_hwnds.contains(&fg) || overlay_hwnds.contains(&fg) {
                        dfs_c.fetch_add(1, Ordering::Relaxed);
                    } else {
                        ufc_c.fetch_add(1, Ordering::Relaxed);
                    }
                    last_fg = fg;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });

        Self {
            stop,
            human_cursor_moves,
            user_focus_changes,
            demo_focus_steals,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> DemoMonitorResult {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        DemoMonitorResult {
            human_cursor_moves: self.human_cursor_moves.load(Ordering::Relaxed),
            user_focus_changes: self.user_focus_changes.load(Ordering::Relaxed),
            demo_focus_steals: self.demo_focus_steals.load(Ordering::Relaxed),
        }
    }
}

struct McpCheckSummary {
    passed: bool,
    steps_ok: usize,
    total_steps: usize,
    png_bytes: usize,
    elapsed_ms: f64,
    detail: String,
}

struct AgentSlot {
    name: String,
    cursor_id: String,
    window_id: WindowId,
    app: TestWin32App,
    phrase_chars: Vec<char>,
    phrase_pos: usize,
}

pub fn run_live_demo(seconds: u64, agents: usize, mcp_check: bool) -> Result<(), String> {
    let seconds = seconds.clamp(1, 120);
    let agents = agents.clamp(1, 4);

    let runtime = Arc::new(Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: true,
        enable_hotkey: true,
        enable_human_monitor: false,
        ..Default::default()
    }));

    let ctrl_c_flag = Arc::new(AtomicBool::new(false));
    let _ctrl_c_installed = install_ctrl_c_handler(Arc::clone(&ctrl_c_flag));

    // Compute tidy 2x2 grid on the primary monitor's work area (right/center side).
    let monitors = list_monitors();
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first());
    let (work_left, work_top, work_w, work_h) = primary
        .map(|m| {
            (
                m.work_area.left,
                m.work_area.top,
                m.work_area.width(),
                m.work_area.height(),
            )
        })
        .unwrap_or((0, 0, 1920, 1080));

    let win_w = 440;
    let win_h = 340;
    let gap = 24;
    let cols = if agents == 1 { 1 } else { 2 };
    let rows = if agents <= 2 { 1 } else { 2 };
    let grid_w = cols * win_w + (cols - 1) * gap;
    let grid_h = rows * win_h + (rows - 1) * gap;
    let base_x = work_left + ((work_w - grid_w).max(0) * 3) / 5;
    let base_y = work_top + (work_h - grid_h).max(0) / 2;

    println!("=== crunch-mouse Live Visual Demo ===");
    println!(
        "Agents: {agents} | Duration: {seconds}s | MCP stdio check: {} | Emergency Stop: Ctrl+Alt+Shift+Escape (or Ctrl+C)",
        if mcp_check { "enabled" } else { "disabled" }
    );
    println!("Move your mouse or type in another window freely — your focus stays untouched.\n");

    let mut slots: Vec<AgentSlot> = Vec::with_capacity(agents);
    let mut demo_hwnds: HashSet<u64> = HashSet::new();

    for i in 0..agents {
        let (name, hex, initial_label) = AGENT_SPECS[i];
        let col = (i % 2) as i32;
        let row = (i / 2) as i32;
        let wx = base_x + col * (win_w + gap);
        let wy = base_y + row * (win_h + gap);
        let title = format!("crunch-mouse Demo [{name}]");

        let app = TestWin32App::spawn_floating(&title, wx, wy, win_w, win_h)?;
        let info = app
            .window_info()
            .ok_or_else(|| format!("failed to inspect demo window for {name}"))?;
        let wid = info.window_id;
        demo_hwnds.insert(app.hwnd());

        let color = CursorColor::from_hex(hex);
        let cursor = runtime
            .create_cursor(name, color, None, Some(format!("demo-{}", i + 1)))
            .map_err(|e| e.to_string())?;
        runtime
            .acquire_window(name, wid, Some(&cursor.cursor_id))
            .map_err(|e| e.to_string())?;
        runtime.set_cursor_activity(&cursor.cursor_id, initial_label);

        slots.push(AgentSlot {
            name: name.to_string(),
            cursor_id: cursor.cursor_id,
            window_id: wid,
            app,
            phrase_chars: DEMO_PHRASES[i].chars().collect(),
            phrase_pos: 0,
        });
    }

    let monitor = DemoMonitor::start(demo_hwnds.clone(), Arc::clone(&runtime));

    // Spawn real MCP stdio round-trip against Agent-1's demo window in the background
    // so it runs concurrently with the live 60 FPS visual animation!
    let mcp_handle = if mcp_check {
        let target_wid = slots[0].window_id.canonical();
        Some(thread::spawn(move || run_live_mcp_stdio_check(&target_wid)))
    } else {
        None
    };

    let start = Instant::now();
    let deadline = Duration::from_secs(seconds);
    let frame_period = Duration::from_millis(16); // ~60 FPS
    let mut frame_idx: u64 = 0;
    let mut emergency_triggered = false;
    let mut emergency_reason = String::new();

    while start.elapsed() < deadline {
        let tick_start = Instant::now();

        // Check global hotkey or Ctrl+C emergency stop.
        if ctrl_c_flag.load(Ordering::SeqCst) {
            runtime.emergency_stop("Ctrl+C pressed");
            emergency_triggered = true;
            emergency_reason = "Ctrl+C".to_string();
            break;
        }
        if runtime.is_emergency_stopped() {
            runtime.sync_overlay_now();
            emergency_triggered = true;
            emergency_reason = "global hotkey Ctrl+Alt+Shift+Escape".to_string();
            break;
        }

        let t = start.elapsed().as_secs_f64();

        for (i, slot) in slots.iter_mut().enumerate() {
            if runtime.is_emergency_stopped() || ctrl_c_flag.load(Ordering::SeqCst) {
                break;
            }

            let phase = i as f64 * 1.57;
            // Smooth Lissajous trajectory inside the orange canvas area (x: 40..360, y: 185..275).
            let cx = 200.0 + 135.0 * (t * (1.8 + 0.25 * i as f64) + phase).sin();
            let cy = 230.0 + 38.0 * (t * (2.6 + 0.3 * i as f64) + phase * 1.3).cos();
            let x = cx.round() as i32;
            let y = cy.round() as i32;

            // Rotate each agent's role label periodically so all 4 activity types are visible.
            let cycle = ((frame_idx / 45) as usize + i) % 4;
            let label = match cycle {
                0 => "Click button",
                1 => "Drag path",
                2 => "Type Japanese",
                _ => "Scroll canvas",
            };

            // Every frame: smooth virtual cursor move at ~60 FPS.
            let _ = runtime.execute_action_with_label(
                &slot.name,
                &slot.cursor_id,
                slot.window_id,
                InputAction::Move { x, y },
                None,
                false,
                Some(label),
            );

            // Stagger richer actions across frames so all 4 windows stay snappy and never block each other.
            let slot_phase = frame_idx + (i as u64) * 7;
            if slot_phase % 70 == 11 {
                // Direct UI Automation InvokePattern / TogglePattern without stealing focus.
                let (el_id, act) = if (frame_idx / 70).is_multiple_of(2) {
                    ("name:Invoke Target", ElementAction::Invoke)
                } else {
                    ("name:Check Target", ElementAction::Toggle)
                };
                let _ = runtime.execute_action_with_label(
                    &slot.name,
                    &slot.cursor_id,
                    slot.window_id,
                    InputAction::InvokeElement {
                        element_id: el_id.into(),
                        element_action: act,
                    },
                    None,
                    false,
                    Some("Click button"),
                );
            } else if slot_phase.is_multiple_of(30) {
                // Click on canvas (visible click ripple + live counter + white dot).
                let _ = runtime.execute_action_with_label(
                    &slot.name,
                    &slot.cursor_id,
                    slot.window_id,
                    InputAction::Click {
                        x,
                        y,
                        button: MouseButton::Left,
                    },
                    None,
                    false,
                    Some("Click button"),
                );
            } else if slot_phase.is_multiple_of(55) {
                // Drag path across canvas (visible drag line in overlay + drag counter).
                let to_x = (x + 70).min(365);
                let to_y = (y + 18).min(275);
                let _ = runtime.execute_action_with_label(
                    &slot.name,
                    &slot.cursor_id,
                    slot.window_id,
                    InputAction::Drag {
                        from_x: x,
                        from_y: y,
                        to_x,
                        to_y,
                        button: MouseButton::Left,
                        steps: 4,
                    },
                    None,
                    false,
                    Some("Drag path"),
                );
            } else if slot_phase.is_multiple_of(22) {
                // Stream 2 Unicode (Japanese + ASCII) chars via background WM_CHAR.
                let mut chunk = String::new();
                for _ in 0..2 {
                    let ch = slot.phrase_chars[slot.phrase_pos % slot.phrase_chars.len()];
                    slot.phrase_pos += 1;
                    chunk.push(ch);
                }
                let _ = runtime.execute_action_with_label(
                    &slot.name,
                    &slot.cursor_id,
                    slot.window_id,
                    InputAction::TypeText {
                        text: chunk,
                        sensitive: false,
                    },
                    None,
                    false,
                    Some("Type Japanese"),
                );
            } else if slot_phase.is_multiple_of(40) {
                // Scroll vertical + horizontal wheel.
                let _ = runtime.execute_action_with_label(
                    &slot.name,
                    &slot.cursor_id,
                    slot.window_id,
                    InputAction::Scroll {
                        x,
                        y,
                        delta_x: if i % 2 == 0 { 60 } else { -60 },
                        delta_y: -120,
                    },
                    None,
                    false,
                    Some("Scroll canvas"),
                );
            }
        }

        frame_idx += 1;
        let elapsed_tick = tick_start.elapsed();
        if elapsed_tick < frame_period {
            thread::sleep(frame_period - elapsed_tick);
        }
    }

    if emergency_triggered {
        println!("EMERGENCY STOPPED ({emergency_reason}) — freezing all virtual cursors for 1s...");
        thread::sleep(Duration::from_secs(1));
    }

    let mcp_summary = mcp_handle.map(|h| {
        h.join().unwrap_or_else(|_| McpCheckSummary {
            passed: false,
            steps_ok: 0,
            total_steps: 9,
            png_bytes: 0,
            elapsed_ms: 0.0,
            detail: "MCP check thread panicked".into(),
        })
    });

    // Capture per-agent delivery stats BEFORE closing windows.
    let mut total_clicks = 0u32;
    let mut total_drags = 0u32;
    let mut total_chars = 0usize;
    let mut total_uia = 0u32;
    let mut per_agent_lines = Vec::new();
    for slot in &slots {
        let snap = slot.app.snapshot();
        let clicks = snap.left_clicks + snap.right_clicks;
        let chars = snap.edit_text.chars().count();
        let uia = snap.button_invokes + snap.check_toggles;
        total_clicks += clicks;
        total_drags += snap.drags;
        total_chars += chars;
        total_uia += uia;
        per_agent_lines.push(format!(
            "  {:<8} | clicks={:<3} drags={:<2} scroll=({:>4},{:>5}) uia_btn={} uia_chk={} edit_chars={}",
            slot.name,
            clicks,
            snap.drags,
            snap.scroll_delta_x,
            snap.scroll_delta_y,
            snap.button_invokes,
            snap.check_toggles,
            chars
        ));
    }

    let ov_stats = runtime.overlay_stats().unwrap_or_default();
    let mon_res = monitor.finish();

    // Cleanly destroy all cursors and close all demo windows.
    for slot in &slots {
        let _ = runtime.release_window(&slot.name, slot.window_id);
        let _ = runtime.destroy_cursor(&slot.cursor_id);
    }
    let hwnds_to_verify: Vec<u64> = slots.iter().map(|s| s.app.hwnd()).collect();
    drop(slots);
    clear_ctrl_c_handler();

    let remaining_open = hwnds_to_verify
        .iter()
        .filter(|&&h| crunch_mouse_win32::window_info_from_hwnd(crunch_mouse_win32::u64_to_hwnd(h), &|_| None).is_some())
        .count();

    println!("\n=== Demo Summary ===");
    for line in per_agent_lines {
        println!("{line}");
    }
    println!(
        "Totals: clicks={total_clicks}, drags={total_drags}, uia_actions={total_uia}, typed_chars={total_chars}"
    );
    println!(
        "Overlay: frames={} avg={:.3}ms p95={:.3}ms",
        ov_stats.frames_rendered, ov_stats.avg_frame_ms, ov_stats.p95_frame_ms
    );
    println!(
        "Non-Interference: demo_focus_steals={} | human_cursor_moves={} | user_focus_changes={}",
        mon_res.demo_focus_steals, mon_res.human_cursor_moves, mon_res.user_focus_changes
    );
    if let Some(mcp) = mcp_summary {
        println!(
            "MCP stdio check: {} ({}/{} steps, png={} bytes, {:.1}ms) — {}",
            if mcp.passed { "PASS" } else { "FAIL" },
            mcp.steps_ok,
            mcp.total_steps,
            mcp.png_bytes,
            mcp.elapsed_ms,
            mcp.detail
        );
    }
    println!(
        "Emergency Stop: {} | Demo windows closed cleanly: {} (remaining={})",
        if emergency_triggered {
            format!("TRIGGERED ({emergency_reason})")
        } else {
            "not triggered (completed normally)".into()
        },
        remaining_open == 0,
        remaining_open
    );

    Ok(())
}

/// Spawns a real child `crunch-mouse mcp --no-overlay --no-hotkey` process and executes
/// a live JSON-RPC 2.0 round-trip over stdio pipes against one of the running demo windows.
fn run_live_mcp_stdio_check(target_window_id: &str) -> McpCheckSummary {
    let t0 = Instant::now();
    let total_steps = 9usize;
    let Ok(exe) = std::env::current_exe() else {
        return McpCheckSummary {
            passed: false,
            steps_ok: 0,
            total_steps,
            png_bytes: 0,
            elapsed_ms: 0.0,
            detail: "cannot resolve current_exe".into(),
        };
    };

    let Ok(mut child) = Command::new(&exe)
        .args(["mcp", "--no-overlay", "--no-hotkey", "--no-human-monitor"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return McpCheckSummary {
            passed: false,
            steps_ok: 0,
            total_steps,
            png_bytes: 0,
            elapsed_ms: 0.0,
            detail: "failed to spawn child mcp process".into(),
        };
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        return McpCheckSummary {
            passed: false,
            steps_ok: 0,
            total_steps,
            png_bytes: 0,
            elapsed_ms: 0.0,
            detail: "failed to open child stdin".into(),
        };
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return McpCheckSummary {
            passed: false,
            steps_ok: 0,
            total_steps,
            png_bytes: 0,
            elapsed_ms: 0.0,
            detail: "failed to open child stdout".into(),
        };
    };
    let mut reader = BufReader::new(stdout);

    let send_rpc = |stdin: &mut std::process::ChildStdin,
                    reader: &mut BufReader<std::process::ChildStdout>,
                    req: Value|
     -> Result<Value, String> {
        writeln!(stdin, "{req}").map_err(|e| format!("write stdin: {e}"))?;
        stdin.flush().map_err(|e| format!("flush stdin: {e}"))?;
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("read stdout: {e}"))?;
        serde_json::from_str(line.trim()).map_err(|e| format!("parse json: {e}"))
    };

    let mut steps_ok = 0usize;
    let mut png_bytes = 0usize;

    let res = (|| -> Result<(), String> {
        // 1. initialize
        let init = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        )?;
        if init["result"]["serverInfo"]["name"] != "crunch-mouse" {
            return Err("unexpected serverInfo".into());
        }
        steps_ok += 1;

        // Notification (no response expected)
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;

        // 2. list_windows
        let lw = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_windows","arguments":{}}}),
        )?;
        let lw_txt = lw["result"]["content"][0]["text"]
            .as_str()
            .ok_or("missing list_windows text")?;
        if !lw_txt.contains(target_window_id) {
            return Err("target demo window not found in list_windows".into());
        }
        steps_ok += 1;

        // 3. create_cursor
        let cc = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"create_cursor","arguments":{"agent_id":"mcp-demo"}}}),
        )?;
        let cc_json: Value = serde_json::from_str(
            cc["result"]["content"][0]["text"]
                .as_str()
                .ok_or("missing create_cursor text")?,
        )
        .map_err(|e| e.to_string())?;
        let cursor_id = cc_json["cursor"]["cursor_id"]
            .as_str()
            .ok_or("missing cursor_id")?
            .to_string();
        steps_ok += 1;

        // 4. acquire_window
        let acq = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"acquire_window","arguments":{"agent_id":"mcp-demo","window_id":target_window_id,"cursor_id":cursor_id}}}),
        )?;
        if acq["result"]["isError"] == true {
            return Err(format!("acquire_window failed: {acq}"));
        }
        steps_ok += 1;

        // 5. click
        let clk = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"click","arguments":{"agent_id":"mcp-demo","cursor_id":cursor_id,"window_id":target_window_id,"x":140,"y":215}}}),
        )?;
        if clk["result"]["isError"] == true {
            return Err(format!("click failed: {clk}"));
        }
        steps_ok += 1;

        // 6. type_text
        let txt = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"type_text","arguments":{"agent_id":"mcp-demo","cursor_id":cursor_id,"window_id":target_window_id,"text":"[MCP OK 日本語] "}}}),
        )?;
        if txt["result"]["isError"] == true {
            return Err(format!("type_text failed: {txt}"));
        }
        steps_ok += 1;

        // 7. screenshot
        let shot = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"screenshot","arguments":{"agent_id":"mcp-demo","cursor_id":cursor_id,"window_id":target_window_id,"target":"window"}}}),
        )?;
        let shot_meta: Value = serde_json::from_str(
            shot["result"]["content"][0]["text"]
                .as_str()
                .ok_or("missing screenshot text")?,
        )
        .map_err(|e| e.to_string())?;
        png_bytes = shot_meta["png_bytes_len"].as_u64().unwrap_or(0) as usize;
        if shot["result"]["content"][1]["mimeType"] != "image/png" || png_bytes == 0 {
            return Err("screenshot did not return image/png".into());
        }
        steps_ok += 1;

        // 8. release_window
        let rel = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"release_window","arguments":{"agent_id":"mcp-demo","window_id":target_window_id}}}),
        )?;
        if rel["result"]["isError"] == true {
            return Err(format!("release_window failed: {rel}"));
        }
        steps_ok += 1;

        // 9. destroy_cursor
        let dst = send_rpc(
            &mut stdin,
            &mut reader,
            json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"destroy_cursor","arguments":{"cursor_id":cursor_id}}}),
        )?;
        if dst["result"]["isError"] == true {
            return Err(format!("destroy_cursor failed: {dst}"));
        }
        steps_ok += 1;

        Ok(())
    })();

    // Close stdin so child `crunch-mouse mcp` exits cleanly on EOF.
    drop(stdin);
    let _ = child.wait();

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    match res {
        Ok(()) => McpCheckSummary {
            passed: true,
            steps_ok,
            total_steps,
            png_bytes,
            elapsed_ms,
            detail: "initialize->list_windows->create_cursor->acquire->click->type_text->screenshot->release->destroy".into(),
        },
        Err(err) => McpCheckSummary {
            passed: false,
            steps_ok,
            total_steps,
            png_bytes,
            elapsed_ms,
            detail: err,
        },
    }
}
