use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    CaptureStatus, CaptureTarget, CharacterProfile, CoordinateSpace, CoreError, CursorColor,
    ElementAction, ImageFormat, InputAction, KernelRequest, KernelResource, LockMode, MonitorInfo,
    MouseButton, OperationMode, PointF64, VerificationStatus,
};
use crunch_mouse_win32::{
    get_foreground_hwnd, get_physical_cursor_pos, list_monitors, measure_process_cpu_percent,
    CaptureOptions, RuntimeConfig, TestOccluderWindow, TestWin32App, UiAutomationBackend,
    Win32Runtime,
};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct ProbeReport {
    pub monitors: Vec<MonitorInfo>,
    pub hotkey_registered: bool,
    pub overlay: OverlayProbeResult,
    pub post_message: PostMessageProbeResult,
    pub ui_automation: UiaProbeResult,
    pub capture: CaptureProbeResult,
    pub phase2: Phase2ProbeResult,
    pub phase3: Phase3ProbeResult,
    pub phase4: Phase4ProbeResult,
    pub non_interference: NonInterferenceSummary,
    pub live_app_readonly_probes: Vec<LiveAppProbe>,
}

#[derive(Debug, Serialize)]
pub struct Phase4ProbeResult {
    pub png_bytes: usize,
    pub png_capture_ms: f64,
    pub vlm_jpeg_bytes: usize,
    pub vlm_jpeg_capture_ms: f64,
    pub jpeg_size_reduction_percent: f64,
    pub diff_compute_ms: f64,
    pub diff_meaningful_change: bool,
    pub diff_ratio: f64,
    pub diff_ssim: f64,
    pub diff_changed_regions: usize,
    pub diff_overlay_rendered: bool,
}

#[derive(Debug, Serialize)]
pub struct Phase3ProbeResult {
    pub kernel_mode: String,
    pub kernel_binary_path: Option<String>,
    pub kernel_bench_checks: usize,
    pub kernel_p50_ms: f64,
    pub kernel_p95_ms: f64,
    pub kernel_avg_ms: f64,
    pub character_badge_rendered: bool,
    pub character_badge_avg_frame_ms: f64,
    pub character_badge_focus_steals: u64,
    pub handoff_verified: bool,
    pub handoff_old_agent_rejected: bool,
    pub handoff_new_agent_succeeded: bool,
}

#[derive(Debug, Serialize)]
pub struct Phase2ProbeResult {
    pub wgc_cold_ms: f64,
    pub wgc_warm_samples: usize,
    pub wgc_warm_avg_ms: f64,
    pub wgc_warm_p95_ms: f64,
    pub wgc_warm_effective_fps: f64,
    pub wgc_speedup_factor: f64,
    pub parallel_agents: usize,
    pub parallel_total_ops: usize,
    pub parallel_wall_ms: f64,
    pub parallel_ops_per_sec: f64,
    pub parallel_lock_conflict_rejected: bool,
    pub parallel_cursor_drifts: u64,
    pub parallel_focus_steals: u64,
    pub verification_real_change_verified: bool,
    pub verification_noop_unverified: bool,
}

#[derive(Debug, Serialize)]
pub struct OverlayProbeResult {
    pub concurrent_cursors: usize,
    pub frames_rendered: u64,
    pub avg_frame_ms: f64,
    pub p95_frame_ms: f64,
    pub max_frame_ms: f64,
    pub theoretical_max_fps: f64,
    pub idle_cpu_percent: f64,
    pub occluded_hidden_verified: bool,
    pub cursor_drift_count: u64,
    pub focus_steal_count: u64,
}

#[derive(Debug, Serialize)]
pub struct PostMessageProbeResult {
    pub samples: usize,
    pub p50_latency_ms: f64,
    pub p95_latency_ms: f64,
    pub max_latency_ms: f64,
    pub left_clicks_received: u32,
    pub right_clicks_received: u32,
    pub double_clicks_received: u32,
    pub drags_received: u32,
    pub scroll_y_received: i32,
    pub scroll_x_received: i32,
    pub unicode_text_expected: String,
    pub unicode_text_received: String,
    pub unicode_text_matched: bool,
    pub enter_key_delivered: bool,
    pub cursor_drift_count: u64,
    pub focus_steal_count: u64,
}

#[derive(Debug, Serialize)]
pub struct UiaProbeResult {
    pub tree_extract_ms: f64,
    pub element_count: usize,
    pub invoke_button_verified: bool,
    pub invoke_latency_ms: f64,
    pub toggle_checkbox_verified: bool,
    pub toggle_latency_ms: f64,
    pub set_value_verified: bool,
    pub set_value_readback: String,
    pub set_value_latency_ms: f64,
    pub cursor_drift_count: u64,
    pub focus_steal_count: u64,
}

#[derive(Debug, Serialize)]
pub struct CaptureProbeResult {
    pub normal_capture_method: String,
    pub normal_capture_ms: f64,
    pub normal_png_bytes: usize,
    pub occluded_capture_method: String,
    pub occluded_capture_ms: f64,
    pub occluded_captured_target_not_occluder: bool,
    pub minimized_status: String,
    pub stale_snapshot_rejected: bool,
    pub stale_snapshot_error: String,
    pub cursor_drift_count: u64,
    pub focus_steal_count: u64,
}

#[derive(Debug, Serialize)]
pub struct NonInterferenceSummary {
    pub total_physical_cursor_drifts: u64,
    pub total_focus_steals: u64,
    pub out_of_target_inputs: Option<u64>,
    pub note: String,
}

#[derive(Debug, Serialize)]
pub struct LiveAppProbe {
    pub category: String,
    pub app_name: String,
    pub class_name: String,
    pub dpi: u32,
    pub minimized: bool,
    pub is_elevated: Option<bool>,
    pub uia_root_ok: bool,
    pub uia_element_count_depth2: usize,
    pub uia_probe_ms: f64,
    pub backends: Vec<String>,
}

/// Continuously samples `GetCursorPos` and `GetForegroundWindow` at 2ms intervals during a phase.
struct InterferenceMonitor {
    stop: Arc<AtomicBool>,
    cursor_drifts: Arc<AtomicU64>,
    focus_changes: Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
}

impl InterferenceMonitor {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let cursor_drifts = Arc::new(AtomicU64::new(0));
        let focus_changes = Arc::new(AtomicU64::new(0));
        let stop_c = Arc::clone(&stop);
        let cd_c = Arc::clone(&cursor_drifts);
        let fc_c = Arc::clone(&focus_changes);

        let initial_pos = get_physical_cursor_pos();
        let initial_fg = get_foreground_hwnd();

        let handle = thread::spawn(move || {
            let mut last_pos = initial_pos;
            let mut last_fg = initial_fg;
            while !stop_c.load(Ordering::Relaxed) {
                let pos = get_physical_cursor_pos();
                let fg = get_foreground_hwnd();
                if pos != last_pos {
                    cd_c.fetch_add(1, Ordering::Relaxed);
                    last_pos = pos;
                }
                if fg != last_fg {
                    fc_c.fetch_add(1, Ordering::Relaxed);
                    last_fg = fg;
                }
                thread::sleep(Duration::from_millis(2));
            }
        });

        Self {
            stop,
            cursor_drifts,
            focus_changes,
            handle: Some(handle),
        }
    }

    fn finish(mut self) -> (u64, u64) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        (
            self.cursor_drifts.load(Ordering::Relaxed),
            self.focus_changes.load(Ordering::Relaxed),
        )
    }
}

pub fn run_phase0_probe(
    save_dir: Option<PathBuf>,
    kernel_path: Option<PathBuf>,
) -> Result<ProbeReport, String> {
    let monitors = list_monitors();
    let runtime = Arc::new(Win32Runtime::new(RuntimeConfig {
        mode: OperationMode::StrictIsolated,
        enable_overlay: true,
        enable_hotkey: true,
        enable_human_monitor: false,
        kernel_path,
        ..Default::default()
    }));
    let hotkey_registered = runtime.is_hotkey_registered();

    // Spawn our own isolated Win32 test window (non-activating, positioned cleanly on primary monitor).
    let test_app = TestWin32App::spawn("crunch-mouse Phase 0 Probe Target", 120, 120, 440, 360)?;
    let win_info = test_app
        .window_info()
        .ok_or_else(|| "failed to inspect spawned test window".to_string())?;
    let window_id = win_info.window_id;
    let sentinel = TestWin32App::spawn_input_sentinel().ok();
    let initial_count = sentinel
        .as_ref()
        .and_then(TestWin32App::observed_input_count);

    // ------------------------------------------------------------------
    // 1. Virtual Cursor Overlay Probe (4 concurrent cursors, occlusion, idle CPU)
    // ------------------------------------------------------------------
    let mon_overlay = InterferenceMonitor::start();
    let mut cursor_ids = Vec::new();
    for i in 0..4 {
        let cur = runtime
            .create_cursor(&format!("agent-{i}"), None, None, Some(format!("task-{i}")))
            .map_err(|e| e.to_string())?;
        cursor_ids.push(cur.cursor_id);
    }
    runtime
        .acquire_window("agent-0", window_id, Some(&cursor_ids[0]))
        .map_err(|e| e.to_string())?;

    // Move cursor across 60 steps to measure overlay frame rendering speed.
    for step in 0..60 {
        let x = 30 + (step * 4) % 280;
        let y = 180 + (step * 2) % 90;
        let _ = runtime.execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::Move { x, y },
            None,
            false,
        );
        thread::sleep(Duration::from_millis(8));
    }
    thread::sleep(Duration::from_millis(60));
    let stats_active = runtime.overlay_stats().unwrap_or_default();

    // Verify occlusion hides the cursor when an occluder covers the target window.
    let occluder = TestOccluderWindow::spawn(80, 80, 520, 440)?;
    let _ = runtime.execute_action(
        "agent-0",
        &cursor_ids[0],
        window_id,
        InputAction::Move { x: 120, y: 210 },
        None,
        false,
    );
    thread::sleep(Duration::from_millis(80));
    let stats_occluded = runtime.overlay_stats().unwrap_or_default();
    let occluded_hidden_verified = stats_occluded.occluded_hidden_cursors >= 1;
    drop(occluder);

    // Measure idle CPU over 1.0s while overlay thread sits idle.
    thread::sleep(Duration::from_millis(400)); // let any click ripple finish
    let idle_cpu_percent = measure_process_cpu_percent(Duration::from_secs(1));
    let (ov_drifts, ov_focus) = mon_overlay.finish();

    let theoretical_max_fps = if stats_active.avg_frame_ms > 0.0 {
        1000.0 / stats_active.avg_frame_ms
    } else {
        0.0
    };
    let overlay_res = OverlayProbeResult {
        concurrent_cursors: cursor_ids.len(),
        frames_rendered: stats_active.frames_rendered,
        avg_frame_ms: round3(stats_active.avg_frame_ms),
        p95_frame_ms: round3(stats_active.p95_frame_ms),
        max_frame_ms: round3(stats_active.max_frame_ms),
        theoretical_max_fps: round1(theoretical_max_fps),
        idle_cpu_percent: round3(idle_cpu_percent),
        occluded_hidden_verified,
        cursor_drift_count: ov_drifts,
        focus_steal_count: ov_focus,
    };

    // ------------------------------------------------------------------
    // 2. PostMessage Background Input Probe
    // ------------------------------------------------------------------
    let mon_pm = InterferenceMonitor::start();
    let mut latencies = Vec::with_capacity(50);
    for i in 0..40 {
        let out = runtime
            .execute_action(
                "agent-0",
                &cursor_ids[0],
                window_id,
                InputAction::Click {
                    x: 80 + (i % 5) * 10,
                    y: 210,
                    button: MouseButton::Left,
                },
                None,
                false,
            )
            .map_err(|e| e.to_string())?;
        latencies.push(out.latency_ms);
    }
    let out_r = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::Click {
                x: 120,
                y: 220,
                button: MouseButton::Right,
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    latencies.push(out_r.latency_ms);

    let out_dbl = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::DoubleClick {
                x: 130,
                y: 220,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    latencies.push(out_dbl.latency_ms);

    let out_drag = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::Drag {
                from_x: 60,
                from_y: 230,
                to_x: 240,
                to_y: 250,
                button: MouseButton::Left,
                steps: 6,
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    latencies.push(out_drag.latency_ms);

    let out_scroll = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::Scroll {
                x: 150,
                y: 220,
                delta_x: 120,
                delta_y: -240,
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    latencies.push(out_scroll.latency_ms);

    let unicode_expected = "Hello crunch-mouse こんにちは世界 2026!".to_string();
    let out_txt = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::TypeText {
                text: unicode_expected.clone(),
                sensitive: false,
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    latencies.push(out_txt.latency_ms);

    let out_key = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::PressKey {
                key: "Enter".into(),
                modifiers: vec![],
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    latencies.push(out_key.latency_ms);

    thread::sleep(Duration::from_millis(60));
    let app_snap = test_app.snapshot();
    let (pm_drifts, pm_focus) = mon_pm.finish();

    latencies.sort_by(|a, b| a.total_cmp(b));
    let p50 = percentile(&latencies, 0.50);
    let p95 = percentile(&latencies, 0.95);
    let max_lat = *latencies.last().unwrap_or(&0.0);

    let post_message_res = PostMessageProbeResult {
        samples: latencies.len(),
        p50_latency_ms: round3(p50),
        p95_latency_ms: round3(p95),
        max_latency_ms: round3(max_lat),
        left_clicks_received: app_snap.left_clicks,
        right_clicks_received: app_snap.right_clicks,
        double_clicks_received: app_snap.double_clicks,
        drags_received: app_snap.drags,
        scroll_y_received: app_snap.scroll_delta_y,
        scroll_x_received: app_snap.scroll_delta_x,
        unicode_text_expected: unicode_expected.clone(),
        unicode_text_received: app_snap.edit_text.clone(),
        unicode_text_matched: app_snap.edit_text.contains(&unicode_expected),
        enter_key_delivered: app_snap.edit_text.ends_with('\n') || !app_snap.key_downs.is_empty(),
        cursor_drift_count: pm_drifts,
        focus_steal_count: pm_focus,
    };

    // ------------------------------------------------------------------
    // 3. UI Automation Probe
    // ------------------------------------------------------------------
    let mon_uia = InterferenceMonitor::start();
    let t_tree = Instant::now();
    let tree = runtime
        .get_ui_tree("agent-0", Some(&cursor_ids[0]), window_id, 4, 100)
        .map_err(|e| e.to_string())?;
    let tree_extract_ms = t_tree.elapsed().as_secs_f64() * 1000.0;

    let before_btn = test_app.snapshot().button_invokes;
    let out_inv = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::InvokeElement {
                element_id: "name:Invoke Target".into(),
                element_action: ElementAction::Invoke,
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(40));
    let invoke_button_verified = test_app.snapshot().button_invokes > before_btn;

    let before_chk = test_app.snapshot().check_toggles;
    let out_tog = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::InvokeElement {
                element_id: "name:Check Target".into(),
                element_action: ElementAction::Toggle,
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(40));
    let toggle_checkbox_verified = test_app.snapshot().check_toggles > before_chk;

    // Locate Edit element from the tree.
    let edit_el_id = find_by_control_type(&tree.root, "Edit")
        .unwrap_or_else(|| "uia:0.2".to_string());
    let uia_val = "UIA日本語ValuePattern".to_string();
    let out_val = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::InvokeElement {
                element_id: edit_el_id,
                element_action: ElementAction::SetValue {
                    value: uia_val.clone(),
                },
            },
            None,
            false,
        )
        .map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_millis(40));
    let readback = test_app.edit_text();
    let (uia_drifts, uia_focus) = mon_uia.finish();

    let ui_automation_res = UiaProbeResult {
        tree_extract_ms: round3(tree_extract_ms),
        element_count: tree.element_count,
        invoke_button_verified,
        invoke_latency_ms: round3(out_inv.latency_ms),
        toggle_checkbox_verified,
        toggle_latency_ms: round3(out_tog.latency_ms),
        set_value_verified: readback == uia_val,
        set_value_readback: readback,
        set_value_latency_ms: round3(out_val.latency_ms),
        cursor_drift_count: uia_drifts,
        focus_steal_count: uia_focus,
    };

    // ------------------------------------------------------------------
    // 4. Window Capture (WGC + Occluded + Minimized + Stale Snapshot)
    // ------------------------------------------------------------------
    let mon_cap = InterferenceMonitor::start();
    let t_cap = Instant::now();
    let cap_normal = runtime
        .screenshot(
            "agent-0",
            Some(&cursor_ids[0]),
            Some(window_id),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .map_err(|e| e.to_string())?;
    let normal_cap_ms = t_cap.elapsed().as_secs_f64() * 1000.0;

    let normal_method = match &cap_normal.status {
        CaptureStatus::Captured { method } => method.clone(),
        other => format!("{other:?}"),
    };
    let snapshot_id = cap_normal
        .meta
        .as_ref()
        .map(|m| m.snapshot_id.clone())
        .unwrap_or_default();

    if let Some(ref dir) = save_dir {
        let _ = std::fs::create_dir_all(dir);
        if !cap_normal.png_bytes.is_empty() {
            let _ = std::fs::write(dir.join("probe_normal.png"), &cap_normal.png_bytes);
        }
    }

    // Occluded capture: place occluder directly over test_app and capture test_app.
    let occluder2 = TestOccluderWindow::spawn(80, 80, 540, 460)?;
    let t_occ = Instant::now();
    let cap_occ = runtime
        .screenshot(
            "agent-0",
            Some(&cursor_ids[0]),
            Some(window_id),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .map_err(|e| e.to_string())?;
    let occ_cap_ms = t_occ.elapsed().as_secs_f64() * 1000.0;
    let occ_method = match &cap_occ.status {
        CaptureStatus::Captured { method } => method.clone(),
        other => format!("{other:?}"),
    };
    if let Some(ref dir) = save_dir {
        if !cap_occ.png_bytes.is_empty() {
            let _ = std::fs::write(dir.join("probe_occluded.png"), &cap_occ.png_bytes);
        }
    }
    // Check that the occluded capture contains the test_app's orange canvas (RGB ~ 238, 136, 34)
    // and NOT the occluder's green (RGB ~ 51, 170, 17).
    let occluded_captured_target_not_occluder =
        png_contains_orange_canvas(&cap_occ.png_bytes);
    drop(occluder2);

    // Minimized capture: mutate test window outside the engine interference window,
    // then monitor strictly around engine `screenshot()` and `resolve_point()`.
    let (cap_drifts_1, cap_focus_1) = mon_cap.finish();
    test_app.minimize();
    let mon_cap_min = InterferenceMonitor::start();
    let cap_min = runtime
        .screenshot(
            "agent-0",
            Some(&cursor_ids[0]),
            Some(window_id),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .map_err(|e| e.to_string())?;
    let minimized_status = format!("{:?}", cap_min.status);
    let (cap_drifts_2, cap_focus_2) = mon_cap_min.finish();
    test_app.restore_noactivate();

    // Stale snapshot rejection after moving/resizing the target window.
    test_app.move_and_resize(160, 150, 480, 390);
    let mon_cap_stale = InterferenceMonitor::start();
    let live_after_move = runtime.resolve_window(window_id).map_err(|e| e.to_string())?;
    let stale_res = runtime.resolve_point(
        &live_after_move,
        PointF64::new(0.5, 0.5),
        CoordinateSpace::Normalized,
        Some(&snapshot_id),
    );
    let (stale_rejected, stale_err) = match stale_res {
        Err(CoreError::StaleSnapshot { reason, .. }) => (true, reason.to_string()),
        Err(other) => (false, other.to_string()),
        Ok(_) => (false, "unexpectedly accepted stale snapshot".into()),
    };

    let (cap_drifts_3, cap_focus_3) = mon_cap_stale.finish();
    let cap_drifts = cap_drifts_1 + cap_drifts_2 + cap_drifts_3;
    let cap_focus = cap_focus_1 + cap_focus_2 + cap_focus_3;
    let capture_res = CaptureProbeResult {
        normal_capture_method: normal_method,
        normal_capture_ms: round3(normal_cap_ms),
        normal_png_bytes: cap_normal.png_bytes.len(),
        occluded_capture_method: occ_method,
        occluded_capture_ms: round3(occ_cap_ms),
        occluded_captured_target_not_occluder,
        minimized_status,
        stale_snapshot_rejected: stale_rejected,
        stale_snapshot_error: stale_err,
        cursor_drift_count: cap_drifts,
        focus_steal_count: cap_focus,
    };

    // ------------------------------------------------------------------
    // 4b. Phase 2 Benchmarks: Pooled WGC + 4-Agent Parallel + Outcome Verification
    // ------------------------------------------------------------------
    runtime.invalidate_capture_session(window_id);
    let t_cold = Instant::now();
    let _ = runtime
        .screenshot(
            "agent-0",
            Some(&cursor_ids[0]),
            Some(window_id),
            CaptureTarget::Window,
            CaptureOptions::default(),
        )
        .map_err(|e| e.to_string())?;
    let wgc_cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

    let mut warm_latencies = Vec::with_capacity(10);
    for _ in 0..10 {
        let t_w = Instant::now();
        let cap_w = runtime
            .screenshot(
                "agent-0",
                Some(&cursor_ids[0]),
                Some(window_id),
                CaptureTarget::Window,
                CaptureOptions::default(),
            )
            .map_err(|e| e.to_string())?;
        if matches!(cap_w.status, CaptureStatus::Captured { .. }) {
            warm_latencies.push(t_w.elapsed().as_secs_f64() * 1000.0);
        }
    }
    warm_latencies.sort_by(|a, b| a.total_cmp(b));
    let warm_avg = if warm_latencies.is_empty() {
        0.0
    } else {
        warm_latencies.iter().sum::<f64>() / warm_latencies.len() as f64
    };
    let warm_p95 = percentile(&warm_latencies, 0.95);
    let warm_fps = if warm_avg > 0.0 { 1000.0 / warm_avg } else { 0.0 };
    let speedup = if warm_avg > 0.0 {
        wgc_cold_ms / warm_avg
    } else {
        0.0
    };

    // Outcome verification (FR-012): real change -> Verified, no-op move -> Unverified.
    let v_real = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::TypeText {
                text: "VerifyPhase2".into(),
                sensitive: false,
            },
            None,
            true,
        )
        .map_err(|e| e.to_string())?;
    let verification_real_change_verified =
        matches!(v_real.verification, VerificationStatus::Verified { .. });

    let v_noop = runtime
        .execute_action(
            "agent-0",
            &cursor_ids[0],
            window_id,
            InputAction::Move { x: 100, y: 200 },
            None,
            true,
        )
        .map_err(|e| e.to_string())?;
    let verification_noop_unverified =
        matches!(v_noop.verification, VerificationStatus::Unverified { .. });

    // 4-agent parallel execution across 4 independent Win32 test windows + lock contention test.
    let mut p_apps = Vec::with_capacity(4);
    let mut p_wids = Vec::with_capacity(4);
    let mut p_cids = Vec::with_capacity(4);
    for i in 0..4 {
        let app_i = TestWin32App::spawn(
            &format!("crunch-mouse P2 Parallel {i}"),
            100 + (i % 2) * 380,
            100 + (i / 2) * 300,
            340,
            260,
        )?;
        let wid_i = app_i
            .window_id()
            .ok_or_else(|| "missing parallel test window id".to_string())?;
        let aid = format!("p2-agent-{i}");
        let cur = runtime
            .create_cursor(&aid, None, None, None)
            .map_err(|e| e.to_string())?;
        runtime
            .acquire_window(&aid, wid_i, Some(&cur.cursor_id))
            .map_err(|e| e.to_string())?;
        p_apps.push(app_i);
        p_wids.push(wid_i);
        p_cids.push(cur.cursor_id);
    }

    // Contention check: p2-agent-1 MUST be rejected when trying to acquire p2-agent-0's window.
    let parallel_lock_conflict_rejected = matches!(
        runtime.acquire_window("p2-agent-1", p_wids[0], Some(&p_cids[1])),
        Err(CoreError::WindowAlreadyOwned { .. })
    );

    let mon_par = InterferenceMonitor::start();
    let t_par = Instant::now();
    let ops_per_agent = 20usize;
    let mut handles = Vec::with_capacity(4);
    for i in 0..4 {
        let rt_c = Arc::clone(&runtime);
        let aid = format!("p2-agent-{i}");
        let cid = p_cids[i].clone();
        let wid = p_wids[i];
        handles.push(thread::spawn(move || -> usize {
            let mut ok = 0usize;
            for step in 0..ops_per_agent {
                let act = if step % 4 == 0 {
                    InputAction::TypeText {
                        text: format!("P{i}"),
                        sensitive: false,
                    }
                } else {
                    InputAction::Click {
                        x: 80 + (step as i32 * 5) % 140,
                        y: 195,
                        button: MouseButton::Left,
                    }
                };
                if rt_c.execute_action(&aid, &cid, wid, act, None, false).is_ok() {
                    ok += 1;
                }
            }
            ok
        }));
    }
    let mut parallel_total_ops = 0usize;
    for h in handles {
        parallel_total_ops += h.join().unwrap_or(0);
    }
    let parallel_wall_ms = t_par.elapsed().as_secs_f64() * 1000.0;
    let (par_drifts, par_focus) = mon_par.finish();
    let parallel_ops_per_sec = if parallel_wall_ms > 0.0 {
        (parallel_total_ops as f64) / (parallel_wall_ms / 1000.0)
    } else {
        0.0
    };

    for i in 0..4 {
        let _ = runtime.cleanup_agent(&format!("p2-agent-{i}"), "probe_complete");
    }
    drop(p_apps);

    let phase2_res = Phase2ProbeResult {
        wgc_cold_ms: round3(wgc_cold_ms),
        wgc_warm_samples: warm_latencies.len(),
        wgc_warm_avg_ms: round3(warm_avg),
        wgc_warm_p95_ms: round3(warm_p95),
        wgc_warm_effective_fps: round1(warm_fps),
        wgc_speedup_factor: round1(speedup),
        parallel_agents: 4,
        parallel_total_ops,
        parallel_wall_ms: round3(parallel_wall_ms),
        parallel_ops_per_sec: round1(parallel_ops_per_sec),
        parallel_lock_conflict_rejected,
        parallel_cursor_drifts: par_drifts,
        parallel_focus_steals: par_focus,
        verification_real_change_verified,
        verification_noop_unverified,
    };

    // ------------------------------------------------------------------
    // 4c. Phase 3 Benchmarks: Lean 4 Kernel Latency + Character Badge + Atomic Handoff
    // ------------------------------------------------------------------
    let k_status = runtime.kernel_status();
    let kernel_mode_str = format!("{:?}", k_status.kernel_mode);
    let mut k_lats = Vec::with_capacity(100);
    let _ = runtime.kernel_gate().check_step(&KernelRequest::RegisterAgent {
        agent_id: "k-bench".into(),
        allow_all_windows: true,
        allowed_windows: vec![],
    });
    for i in 0..100usize {
        let t_k = Instant::now();
        let req = if i % 2 == 0 {
            KernelRequest::AcquireResource {
                agent_id: "k-bench".into(),
                resource: KernelResource::DisplayConfiguration,
                lock_mode: LockMode::SharedRead,
            }
        } else {
            KernelRequest::AcquireResource {
                agent_id: "k-bench".into(),
                resource: KernelResource::PhysicalInput,
                lock_mode: LockMode::ExclusiveWrite,
            }
        };
        let _ = runtime.kernel_gate().check_step(&req);
        k_lats.push(t_k.elapsed().as_secs_f64() * 1000.0);
    }
    let _ = runtime.kernel_gate().check_step(&KernelRequest::ReleaseAgent {
        agent_id: "k-bench".into(),
    });
    k_lats.sort_by(|a, b| a.total_cmp(b));
    let k_p50 = percentile(&k_lats, 0.50);
    let k_p95 = percentile(&k_lats, 0.95);
    let k_avg = k_lats.iter().sum::<f64>() / k_lats.len().max(1) as f64;

    // Character PNG badge + GM assign_window + update_task_progress + atomic handoff_window.
    let badge_png_path = std::env::var("CRUNCH_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("crunch_mouse_probe_badge.png");
    let _ = write_probe_badge_png(&badge_png_path);

    let p3_app = TestWin32App::spawn("crunch-mouse P3 Handoff Target", 140, 140, 420, 320)?;
    let p3_wid = p3_app
        .window_id()
        .ok_or_else(|| "missing P3 test window id".to_string())?;
    let mon_p3 = InterferenceMonitor::start();
    let (alice_cur, _) = runtime
        .assign_window(
            "p3-alice",
            p3_wid,
            Some("task-alpha".into()),
            None,
            Some(CharacterProfile {
                character_id: Some("char-alice".into()),
                character_name: Some("Alice".into()),
                icon_path: Some(badge_png_path.display().to_string()),
            }),
            CursorColor::from_hex("#FF6E40"),
            true,
        )
        .map_err(|e| e.to_string())?;
    let _ = runtime.update_task_progress(
        "p3-alice",
        Some(&alice_cur.cursor_id),
        Some("task-alpha".into()),
        Some(55),
        Some("Drafting".into()),
    );
    let frames_before_badge = runtime.overlay_stats().map(|s| s.frames_rendered).unwrap_or(0);
    for step in 0..15 {
        let _ = runtime.execute_action_with_label(
            "p3-alice",
            &alice_cur.cursor_id,
            p3_wid,
            InputAction::Move {
                x: 60 + step * 12,
                y: 210,
            },
            None,
            false,
            Some("Drafting"),
        );
        thread::sleep(Duration::from_millis(8));
    }
    thread::sleep(Duration::from_millis(40));
    let stats_badge = runtime.overlay_stats().unwrap_or_default();
    let character_badge_rendered = stats_badge.frames_rendered > frames_before_badge;

    // Atomic handoff from p3-alice to p3-bob!
    let handoff = runtime
        .handoff_window(
            "p3-alice",
            "p3-bob",
            p3_wid,
            Some("task-beta".into()),
            Some(CharacterProfile {
                character_id: Some("char-bob".into()),
                character_name: Some("Bob".into()),
                icon_path: Some(badge_png_path.display().to_string()),
            }),
            CursorColor::from_hex("#00B4FF"),
            Some("Reviewing".into()),
        )
        .map_err(|e| e.to_string())?;

    let handoff_old_agent_rejected = runtime
        .execute_action(
            "p3-alice",
            &alice_cur.cursor_id,
            p3_wid,
            InputAction::Click {
                x: 100,
                y: 210,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .is_err();
    let handoff_new_agent_succeeded = runtime
        .execute_action(
            "p3-bob",
            &handoff.to_cursor_id,
            p3_wid,
            InputAction::Click {
                x: 100,
                y: 210,
                button: MouseButton::Left,
            },
            None,
            false,
        )
        .is_ok();
    let (p3_drifts, p3_focus) = mon_p3.finish();

    let _ = runtime.cleanup_agent("p3-alice", "probe_done");
    let _ = runtime.cleanup_agent("p3-bob", "probe_done");
    drop(p3_app);
    let _ = std::fs::remove_file(&badge_png_path);

    let phase3_res = Phase3ProbeResult {
        kernel_mode: kernel_mode_str,
        kernel_binary_path: k_status.binary_path,
        kernel_bench_checks: k_lats.len(),
        kernel_p50_ms: round3(k_p50),
        kernel_p95_ms: round3(k_p95),
        kernel_avg_ms: round3(k_avg),
        character_badge_rendered,
        character_badge_avg_frame_ms: round3(stats_badge.avg_frame_ms),
        character_badge_focus_steals: p3_focus,
        handoff_verified: handoff_old_agent_rejected && handoff_new_agent_succeeded,
        handoff_old_agent_rejected,
        handoff_new_agent_succeeded,
    };

    // ------------------------------------------------------------------
    // 4d. Phase 4: VLM Capture Optimization (PNG vs JPEG+Downscale) & Image Diff
    // ------------------------------------------------------------------
    let mon_p4 = InterferenceMonitor::start();
    let t_png = Instant::now();
    let p4_png = runtime
        .screenshot(
            "agent-0",
            Some(&cursor_ids[0]),
            Some(window_id),
            CaptureTarget::Client,
            CaptureOptions {
                format: ImageFormat::Png,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
    let png_capture_ms = t_png.elapsed().as_secs_f64() * 1000.0;

    let t_jpg = Instant::now();
    let p4_jpg = runtime
        .screenshot(
            "agent-0",
            Some(&cursor_ids[0]),
            Some(window_id),
            CaptureTarget::Client,
            CaptureOptions {
                max_width: Some(320),
                format: ImageFormat::Jpeg,
                quality: 75,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
    let vlm_jpeg_capture_ms = t_jpg.elapsed().as_secs_f64() * 1000.0;

    // Trigger an actual visual text update in the target window, then capture with diff overlay.
    let _ = runtime.screenshot(
        "agent-0",
        Some(&cursor_ids[0]),
        Some(window_id),
        CaptureTarget::Client,
        CaptureOptions {
            format: ImageFormat::Png,
            ..Default::default()
        },
    );
    let _ = runtime.execute_action(
        "agent-0",
        &cursor_ids[0],
        window_id,
        InputAction::TypeText {
            text: "Phase4DiffCheck".into(),
            sensitive: false,
        },
        None,
        true,
    );
    let t_diff = Instant::now();
    let p4_diff_cap = runtime
        .screenshot(
            "agent-0",
            Some(&cursor_ids[0]),
            Some(window_id),
            CaptureTarget::Client,
            CaptureOptions {
                format: ImageFormat::Png,
                include_diff_overlay: true,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
    let diff_compute_ms = t_diff.elapsed().as_secs_f64() * 1000.0;
    let (p4_drifts, p4_focus) = mon_p4.finish();

    let png_len = p4_png.png_bytes.len();
    let jpg_len = p4_jpg.png_bytes.len();
    let reduction = if png_len > 0 {
        (1.0 - (jpg_len as f64 / png_len as f64)) * 100.0
    } else {
        0.0
    };
    let diff_info = p4_diff_cap.diff.as_ref();
    let phase4_res = Phase4ProbeResult {
        png_bytes: png_len,
        png_capture_ms: round3(png_capture_ms),
        vlm_jpeg_bytes: jpg_len,
        vlm_jpeg_capture_ms: round3(vlm_jpeg_capture_ms),
        jpeg_size_reduction_percent: round1(reduction),
        diff_compute_ms: round3(diff_compute_ms),
        diff_meaningful_change: diff_info.is_some_and(|d| d.meaningful_change),
        diff_ratio: diff_info.map(|d| d.diff_ratio).unwrap_or(0.0),
        diff_ssim: diff_info.map(|d| d.ssim).unwrap_or(1.0),
        diff_changed_regions: diff_info.map(|d| d.changed_regions.len()).unwrap_or(0),
        diff_overlay_rendered: matches!(p4_diff_cap.status, CaptureStatus::Captured { .. })
            && !p4_diff_cap.png_bytes.is_empty(),
    };

    // ------------------------------------------------------------------
    // 5. Read-Only Live App Compatibility Probe (ZERO writes/focus changes!)
    // ------------------------------------------------------------------
    let mut live_probes = Vec::new();
    let all_windows = runtime.list_windows(false);
    let targets = [
        ("Win32 Test App", &["crunch-mouse.exe"][..]),
        ("Notepad", &["notepad.exe"][..]),
        ("Explorer", &["explorer.exe"][..]),
        ("Chrome", &["chrome.exe"][..]),
        ("Edge", &["msedge.exe"][..]),
        ("VS Code", &["code.exe"][..]),
        ("Blender", &["blender.exe"][..]),
    ];
    for (cat, exes) in targets {
        if let Some(w) = all_windows.iter().find(|win| {
            let lower = win.app_name.to_ascii_lowercase();
            exes.iter().any(|e| lower == *e)
        }) {
            let t0 = Instant::now();
            let uia = UiAutomationBackend::get_ui_tree(w, 2, 60);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            live_probes.push(LiveAppProbe {
                category: cat.to_string(),
                app_name: w.app_name.clone(),
                class_name: w.class_name.clone(),
                dpi: w.dpi,
                minimized: w.minimized,
                is_elevated: w.is_elevated,
                uia_root_ok: uia.is_ok(),
                uia_element_count_depth2: uia.as_ref().map(|t| t.element_count).unwrap_or(0),
                uia_probe_ms: round3(ms),
                backends: w
                    .available_backends
                    .iter()
                    .map(|b| format!("{b:?}"))
                    .collect(),
            });
        }
    }

    // Cleanup cursors cleanly.
    for cid in &cursor_ids {
        let _ = runtime.destroy_cursor(cid);
    }

    let total_drifts =
        ov_drifts + pm_drifts + uia_drifts + cap_drifts + par_drifts + p3_drifts + p4_drifts;
    let total_focus =
        ov_focus + pm_focus + uia_focus + cap_focus + par_focus + p3_focus + p4_focus;

    Ok(ProbeReport {
        monitors,
        hotkey_registered,
        overlay: overlay_res,
        post_message: post_message_res,
        ui_automation: ui_automation_res,
        capture: capture_res,
        phase2: phase2_res,
        phase3: phase3_res,
        phase4: phase4_res,
        non_interference: NonInterferenceSummary {
            total_physical_cursor_drifts: total_drifts,
            total_focus_steals: total_focus,
            out_of_target_inputs: initial_count.and_then(|initial| {
                sentinel.as_ref()?.observed_input_count()?.checked_sub(initial)
            }),
            note: "Counts queued input and control notifications on one unassigned test window only. Null means unavailable. Cursor and focus changes are observations, not attribution. / 未割当のテスト窓1個で入力メッセージと操作通知を計測。null は未計測です。移動やフォーカス変化の原因は判定しません。".into(),
        },
        live_app_readonly_probes: live_probes,
    })
}

fn find_by_control_type(node: &crunch_mouse_core::UiElementNode, ctl: &str) -> Option<String> {
    if node.control_type == ctl {
        return Some(node.element_id.clone());
    }
    for c in &node.children {
        if let Some(found) = find_by_control_type(c, ctl) {
            return Some(found);
        }
    }
    None
}

fn png_contains_orange_canvas(png_bytes: &[u8]) -> bool {
    if png_bytes.is_empty() {
        return false;
    }
    let decoder = png::Decoder::new(png_bytes);
    let Ok(mut reader) = decoder.read_info() else {
        return false;
    };
    let mut buf = vec![0; reader.output_buffer_size()];
    let Ok(info) = reader.next_frame(&mut buf) else {
        return false;
    };
    let bytes = &buf[..info.buffer_size()];
    let mut orange_pixels = 0usize;
    let step = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        _ => return false,
    };
    for chunk in bytes.chunks_exact(step) {
        let (r, g, b) = (chunk[0], chunk[1], chunk[2]);
        // TestWin32App paints COLORREF 0x002288EE -> R=0xEE(238), G=0x88(136), B=0x22(34)
        if r > 200 && (100..=170).contains(&g) && b < 70 {
            orange_pixels += 1;
        }
    }
    orange_pixels > 500
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64) * p).ceil() as usize;
    sorted[idx.saturating_sub(1).min(sorted.len() - 1)]
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn write_probe_badge_png(path: &std::path::Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let w = 32u32;
    let h = 32u32;
    let mut data = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            data[i] = (x * 8) as u8;
            data[i + 1] = 160;
            data[i + 2] = (255 - y * 8) as u8;
            data[i + 3] = 255;
        }
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&data).map_err(|e| e.to_string())
}
