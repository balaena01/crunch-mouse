#[cfg(windows)]
mod demo;
#[cfg(windows)]
mod probe;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use crunch_mouse_core::{OperationMode, ReplayMode};
use crunch_mouse_mcp::{serve_stdio_responsive, spawn_loopback_http};
use crunch_mouse_runtime::RuntimeConfig;
use tracing_subscriber::EnvFilter;

#[cfg(windows)]
type PlatformRuntime = crunch_mouse_win32::Win32Runtime;

#[cfg(target_os = "linux")]
type PlatformRuntime = crunch_mouse_linux::LinuxRuntime;

#[cfg(target_os = "macos")]
type PlatformRuntime = crunch_mouse_macos::MacosRuntime;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
type PlatformRuntime =
    crunch_mouse_runtime::MouseRuntime<crunch_mouse_runtime::StubPlatformBackend>;

#[derive(Debug, Parser)]
#[command(
    name = "crunch-mouse",
    version,
    about = "Multi-Agent Computer Use Engine with non-interfering virtual cursors"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(
        about = "Check capabilities without taking a screenshot / 画面を取得せず環境を診断します"
    )]
    Diagnose {
        #[arg(long, help = "Print machine-readable JSON / JSON形式で出力します")]
        json: bool,
    },
    /// Start the MCP JSON-RPC 2.0 server over stdio (and optionally loopback-only HTTP)
    Mcp {
        /// Disable transparent virtual cursor overlay
        #[arg(long)]
        no_overlay: bool,
        /// Disable global emergency-stop hotkey registration
        #[arg(long)]
        no_hotkey: bool,
        /// Disable background human-priority preemption monitor
        #[arg(long)]
        no_human_monitor: bool,
        /// Optional JSONL audit log file path (FR-029)
        #[arg(long)]
        audit_log: Option<PathBuf>,
        /// Optional path to Lean 4 formal kernel binary (or CRUNCH_MOUSE_KERNEL env)
        #[arg(long)]
        kernel: Option<PathBuf>,
        /// Optional loopback-only (127.0.0.1) HTTP JSON-RPC port (disabled by default)
        #[arg(long)]
        http_port: Option<u16>,
        /// Bearer token required when --http-port is enabled (or CRUNCH_MOUSE_TOKEN env)
        #[arg(long)]
        auth_token: Option<String>,
    },
    /// Run Phase 0 + Phase 2 + Phase 3 empirical technical verification and non-interference probe
    Probe {
        /// Emit machine-readable JSON report
        #[arg(long)]
        json: bool,
        /// Optional directory to save diagnostic PNG captures (e.g. ./probe-artifacts)
        #[arg(long)]
        save_artifacts_dir: Option<PathBuf>,
        /// Optional path to Lean 4 formal kernel binary (or CRUNCH_MOUSE_KERNEL env)
        #[arg(long)]
        kernel: Option<PathBuf>,
    },
    /// Run a live visual multi-agent demo with up to 4 concurrent virtual cursors and MCP check
    Demo {
        /// Duration in seconds before clean auto-exit (1..=120)
        #[arg(long, default_value_t = 15)]
        seconds: u64,
        /// Number of concurrent virtual cursors / test windows (1..=4)
        #[arg(long, default_value_t = 4)]
        agents: usize,
        /// Skip the live child-process MCP stdio JSON-RPC round-trip check
        #[arg(long)]
        no_mcp_check: bool,
    },
    /// List operable Windows top-level windows and inferred input backends
    Windows {
        /// Include invisible / tool windows
        #[arg(long)]
        all: bool,
        /// Emit JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Replay a recorded JSONL audit log visually on the overlay (default) or in live execute mode (FR-030)
    Replay {
        /// Path to the JSONL audit log file
        #[arg(long)]
        log: PathBuf,
        /// Re-execute actions against live windows after re-verifying safety/kernel checks (default: visual-only)
        #[arg(long)]
        execute: bool,
        /// Playback speed multiplier for visual replay (default: 1.0)
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
        /// Disable overlay window during headless replay
        #[arg(long)]
        no_overlay: bool,
        /// Emit JSON replay summary
        #[arg(long)]
        json: bool,
    },
    /// Internal hidden helper for macOS transparent click-through NSPanel virtual cursor overlay
    #[cfg(target_os = "macos")]
    #[command(name = "macos-overlay-helper", hide = true)]
    MacosOverlayHelper,
    /// Internal hidden helper for macOS Carbon RegisterEventHotKey emergency-stop listener
    #[cfg(target_os = "macos")]
    #[command(name = "macos-hotkey-helper", hide = true)]
    MacosHotkeyHelper {
        #[arg(long)]
        modifiers: u32,
        #[arg(long)]
        vk: u32,
    },
}

fn main() {
    // Log exclusively to stderr so stdout stays 100% clean for MCP JSON-RPC framing.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Diagnose { json } => {
            let report = PlatformRuntime::diagnose_environment();
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).expect("environment report")
                );
            } else {
                println!(
                    "{} {} ({})",
                    report.platform, report.architecture, report.session
                );
                for (label, ready) in [
                    ("Window discovery / ウィンドウ検出", report.window_discovery),
                    ("UI tree / 要素参照", report.native_tree),
                    ("Window capture / 画像取得", report.native_capture),
                    ("Element actions / 要素操作", report.native_element_actions),
                    ("Coordinate input / 座標入力", report.native_coordinates),
                ] {
                    let state = match ready {
                        Some(true) => "prerequisites met / 前提条件を満たしています",
                        Some(false) => "unavailable / 利用不可",
                        None => "unchecked / 未確認",
                    };
                    println!("{label}  {state}");
                }
                for note in report.guidance {
                    println!("{note}");
                }
            }
        }
        Commands::Mcp {
            no_overlay,
            no_hotkey,
            no_human_monitor,
            audit_log,
            kernel,
            http_port,
            auth_token,
        } => {
            let runtime = Arc::new(PlatformRuntime::new(RuntimeConfig {
                mode: OperationMode::StrictIsolated,
                enable_overlay: !no_overlay,
                enable_hotkey: !no_hotkey,
                enable_human_monitor: !no_human_monitor,
                audit_log_path: audit_log,
                kernel_path: kernel,
                ..Default::default()
            }));

            #[cfg(windows)]
            if let Some(ports) = std::env::var_os("CRUNCH_MOUSE_CHROME_CDP_PORTS") {
                for port in ports.to_string_lossy().split(',') {
                    if crunch_mouse_win32::cdp::register_chrome_port(&runtime, port).is_err() {
                        eprintln!("Skipped an unavailable Chrome port. Mouse will continue. / 確認できないChromeのポートを除外し、Mouseを起動します。");
                    }
                }
            }
            if let Some(port) = http_port {
                let effective_token = auth_token
                    .or_else(|| std::env::var("CRUNCH_MOUSE_TOKEN").ok())
                    .filter(|t| !t.trim().is_empty());
                let Some(token) = effective_token else {
                    eprintln!(
                        "error: --http-port requires --auth-token or CRUNCH_MOUSE_TOKEN (FR-028)"
                    );
                    std::process::exit(2);
                };
                match spawn_loopback_http(Arc::clone(&runtime), port, token) {
                    Ok(addr) => {
                        eprintln!("crunch-mouse loopback HTTP listening on http://{addr}");
                    }
                    Err(e) => {
                        eprintln!("error: failed to start loopback HTTP server: {e}");
                        std::process::exit(1);
                    }
                }
            }

            let stdin = io::stdin();
            let stdout = io::stdout();
            if let Err(e) = serve_stdio_responsive(&runtime, stdin.lock(), stdout) {
                eprintln!("crunch-mouse mcp stdio error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Probe {
            json,
            save_artifacts_dir,
            kernel,
        } => {
            #[cfg(windows)]
            match probe::run_phase0_probe(save_artifacts_dir, kernel) {
                Ok(report) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&report).unwrap_or_default()
                        );
                    } else {
                        print_human_probe_report(&report);
                    }
                }
                Err(e) => {
                    eprintln!("probe failed: {e}");
                    std::process::exit(1);
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (json, save_artifacts_dir, kernel);
                eprintln!(
                    "probe is not yet implemented on '{}' (Phase 1 cross-platform stub; native Linux/macOS probe lands in Phase 2/3)",
                    std::env::consts::OS
                );
                std::process::exit(2);
            }
        }
        Commands::Demo {
            seconds,
            agents,
            no_mcp_check,
        } => {
            #[cfg(windows)]
            if let Err(e) = demo::run_live_demo(seconds, agents, !no_mcp_check) {
                eprintln!("demo failed: {e}");
                std::process::exit(1);
            }
            #[cfg(not(windows))]
            {
                let _ = (seconds, agents, no_mcp_check);
                eprintln!(
                    "demo is not yet implemented on '{}' (Phase 1 cross-platform stub; native Linux/macOS demo lands in Phase 2/3)",
                    std::env::consts::OS
                );
                std::process::exit(2);
            }
        }
        Commands::Windows { all, json } => {
            let runtime = PlatformRuntime::new(RuntimeConfig {
                mode: OperationMode::StrictIsolated,
                enable_overlay: false,
                enable_hotkey: false,
                ..Default::default()
            });
            let list = runtime.list_windows(all);
            if json {
                println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
            } else {
                println!(
                    "{:<34} {:<18} {:<6} {:<5} {:<24} TITLE",
                    "WINDOW_ID", "APP", "DPI", "MIN", "BACKENDS"
                );
                for w in &list {
                    let backends: Vec<String> = w
                        .available_backends
                        .iter()
                        .map(|b| format!("{b:?}"))
                        .collect();
                    let title: String = w.title.chars().take(48).collect();
                    println!(
                        "{:<34} {:<18} {:<6} {:<5} {:<24} {}",
                        w.canonical_id,
                        truncate(&w.app_name, 17),
                        w.dpi,
                        if w.minimized { "yes" } else { "no" },
                        truncate(&backends.join(","), 23),
                        title
                    );
                }
                println!("\nTotal windows: {}", list.len());
            }
        }
        Commands::Replay {
            log,
            execute,
            speed,
            no_overlay,
            json,
        } => {
            let runtime = PlatformRuntime::new(RuntimeConfig {
                mode: OperationMode::StrictIsolated,
                enable_overlay: !no_overlay,
                enable_hotkey: false,
                enable_human_monitor: false,
                ..Default::default()
            });
            let mode = if execute {
                ReplayMode::Execute
            } else {
                ReplayMode::Visual
            };
            match runtime.replay_audit_log(&log, mode, speed) {
                Ok(summary) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&summary).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Replay ({:?}): total={} replayed={} skipped_redacted={} rejected={} failed={}",
                            summary.mode,
                            summary.total_entries,
                            summary.replayed,
                            summary.skipped_redacted,
                            summary.rejected,
                            summary.failed
                        );
                    }
                }
                Err(e) => {
                    eprintln!("replay failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        #[cfg(target_os = "macos")]
        Commands::MacosOverlayHelper => {
            let code = crunch_mouse_macos::run_macos_overlay_helper();
            std::process::exit(code);
        }
        #[cfg(target_os = "macos")]
        Commands::MacosHotkeyHelper { modifiers, vk } => {
            let code = crunch_mouse_macos::run_macos_hotkey_helper(
                crunch_mouse_runtime::HotkeyConfig { modifiers, vk },
            );
            std::process::exit(code);
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

#[cfg(windows)]
fn print_human_probe_report(r: &probe::ProbeReport) {
    println!("=== crunch-mouse Phase 0 Empirical Probe ===");
    println!(
        "Monitors: {} | Hotkey registered: {}",
        r.monitors.len(),
        r.hotkey_registered
    );
    for m in &r.monitors {
        println!(
            "  - {} ({}x{} at {},{} DPI {}x{} primary={})",
            m.id,
            m.rect.width(),
            m.rect.height(),
            m.rect.left,
            m.rect.top,
            m.dpi_x,
            m.dpi_y,
            m.is_primary
        );
    }
    println!("\n[1] Virtual Cursor Overlay");
    println!(
        "  concurrent_cursors={} frames={} avg={:.3}ms p95={:.3}ms max={:.3}ms (~{:.1} FPS cap)",
        r.overlay.concurrent_cursors,
        r.overlay.frames_rendered,
        r.overlay.avg_frame_ms,
        r.overlay.p95_frame_ms,
        r.overlay.max_frame_ms,
        r.overlay.theoretical_max_fps
    );
    println!(
        "  idle_cpu={:.3}% occluded_hidden={} cursor_drifts={} focus_steals={}",
        r.overlay.idle_cpu_percent,
        r.overlay.occluded_hidden_verified,
        r.overlay.cursor_drift_count,
        r.overlay.focus_steal_count
    );
    println!("\n[2] PostMessage Background Input");
    println!(
        "  samples={} p50={:.3}ms p95={:.3}ms max={:.3}ms",
        r.post_message.samples,
        r.post_message.p50_latency_ms,
        r.post_message.p95_latency_ms,
        r.post_message.max_latency_ms
    );
    println!(
        "  clicks={} right={} dbl={} drags={} scroll=({},{}) enter_key={} unicode_match={}",
        r.post_message.left_clicks_received,
        r.post_message.right_clicks_received,
        r.post_message.double_clicks_received,
        r.post_message.drags_received,
        r.post_message.scroll_x_received,
        r.post_message.scroll_y_received,
        r.post_message.enter_key_delivered,
        r.post_message.unicode_text_matched
    );
    println!(
        "  cursor_drifts={} focus_steals={}",
        r.post_message.cursor_drift_count, r.post_message.focus_steal_count
    );
    println!("\n[3] UI Automation");
    println!(
        "  tree_ms={:.3}ms elements={} invoke={}({:.3}ms) toggle={}({:.3}ms) set_value={}({:.3}ms)",
        r.ui_automation.tree_extract_ms,
        r.ui_automation.element_count,
        r.ui_automation.invoke_button_verified,
        r.ui_automation.invoke_latency_ms,
        r.ui_automation.toggle_checkbox_verified,
        r.ui_automation.toggle_latency_ms,
        r.ui_automation.set_value_verified,
        r.ui_automation.set_value_latency_ms
    );
    println!(
        "  cursor_drifts={} focus_steals={}",
        r.ui_automation.cursor_drift_count, r.ui_automation.focus_steal_count
    );
    println!("\n[4] Window Capture & Stale Snapshot");
    println!(
        "  normal={} ({:.3}ms, {} bytes) | occluded={} ({:.3}ms, target_pixels_ok={})",
        r.capture.normal_capture_method,
        r.capture.normal_capture_ms,
        r.capture.normal_png_bytes,
        r.capture.occluded_capture_method,
        r.capture.occluded_capture_ms,
        r.capture.occluded_captured_target_not_occluder
    );
    println!(
        "  minimized_status={} | stale_snapshot_rejected={} ({})",
        r.capture.minimized_status,
        r.capture.stale_snapshot_rejected,
        r.capture.stale_snapshot_error
    );
    println!(
        "\n[4b] Phase 2: WGC Pool, 4-Agent Concurrency & Verification"
    );
    println!(
        "  wgc_cold={:.3}ms | wgc_warm({}x): avg={:.3}ms p95={:.3}ms (~{:.1} FPS, {:.1}x speedup)",
        r.phase2.wgc_cold_ms,
        r.phase2.wgc_warm_samples,
        r.phase2.wgc_warm_avg_ms,
        r.phase2.wgc_warm_p95_ms,
        r.phase2.wgc_warm_effective_fps,
        r.phase2.wgc_speedup_factor
    );
    println!(
        "  parallel({} agents, {} ops): wall={:.3}ms ({:.1} ops/s) conflict_rejected={} drifts={} focus_steals={}",
        r.phase2.parallel_agents,
        r.phase2.parallel_total_ops,
        r.phase2.parallel_wall_ms,
        r.phase2.parallel_ops_per_sec,
        r.phase2.parallel_lock_conflict_rejected,
        r.phase2.parallel_cursor_drifts,
        r.phase2.parallel_focus_steals
    );
    println!(
        "  outcome_verification: real_change_verified={} noop_unverified={}",
        r.phase2.verification_real_change_verified,
        r.phase2.verification_noop_unverified
    );
    println!(
        "\n[4c] Phase 3: Lean 4 Kernel, Character Cursors & Atomic Handoff"
    );
    println!(
        "  kernel_mode={} ({} checks): p50={:.3}ms p95={:.3}ms avg={:.3}ms",
        r.phase3.kernel_mode,
        r.phase3.kernel_bench_checks,
        r.phase3.kernel_p50_ms,
        r.phase3.kernel_p95_ms,
        r.phase3.kernel_avg_ms
    );
    println!(
        "  handoff_verified={} old_agent_rejected={} new_agent_ok={} | char_badge_ok={} ({:.3}ms/frame, focus_steals={})",
        r.phase3.handoff_verified,
        r.phase3.handoff_old_agent_rejected,
        r.phase3.handoff_new_agent_succeeded,
        r.phase3.character_badge_rendered,
        r.phase3.character_badge_avg_frame_ms,
        r.phase3.character_badge_focus_steals
    );
    println!(
        "\n[4d] Phase 4: VLM Capture Optimization & Image Diff"
    );
    println!(
        "  png={} bytes ({:.3}ms) | vlm_jpeg(q=75,w<=320)={} bytes ({:.3}ms, {:.1}% smaller)",
        r.phase4.png_bytes,
        r.phase4.png_capture_ms,
        r.phase4.vlm_jpeg_bytes,
        r.phase4.vlm_jpeg_capture_ms,
        r.phase4.jpeg_size_reduction_percent
    );
    println!(
        "  image_diff: latency={:.3}ms meaningful={} diff_ratio={:.4} ssim={:.4} regions={} overlay_ok={}",
        r.phase4.diff_compute_ms,
        r.phase4.diff_meaningful_change,
        r.phase4.diff_ratio,
        r.phase4.diff_ssim,
        r.phase4.diff_changed_regions,
        r.phase4.diff_overlay_rendered
    );
    println!(
        "\n[5] Non-Interference Summary: drifts={} focus_steals={} out_of_target={}",
        r.non_interference.total_physical_cursor_drifts,
        r.non_interference.total_focus_steals,
        r.non_interference
            .out_of_target_inputs
            .map(|n| n.to_string())
            .unwrap_or_else(|| "unavailable / 未計測".to_string())
    );
    println!("{}", r.non_interference.note);
    println!(
        "\n[6] Read-Only Live App Probes ({} apps found)",
        r.live_app_readonly_probes.len()
    );
    for p in &r.live_app_readonly_probes {
        println!(
            "  - {:<14} ({:<16}) class={:<28} dpi={} uia_ok={} nodes_d2={} ({:.2}ms)",
            p.category,
            p.app_name,
            truncate(&p.class_name, 27),
            p.dpi,
            p.uia_root_ok,
            p.uia_element_count_depth2,
            p.uia_probe_ms
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnose_options_only_parse_without_starting_a_runtime() {
        let cli = Cli::try_parse_from(["crunch-mouse", "diagnose", "--json"]).unwrap();
        assert!(matches!(cli.command, Commands::Diagnose { json: true }));
        let report = crunch_mouse_runtime::EnvironmentReport::new("fixture");
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["architecture"], std::env::consts::ARCH);
        assert_eq!(json["shared_pointer_injection"], false);
        for key in [
            "hotkey_registered",
            "native_tree",
            "native_capture",
            "human_monitor_running",
        ] {
            assert!(json.get(key).unwrap().is_null());
        }
    }
}
