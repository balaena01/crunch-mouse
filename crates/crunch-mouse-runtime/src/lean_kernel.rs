use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crunch_mouse_core::{
    compute_avg_p95, default_formal_guarantee_boundary, default_os_runtime_boundary,
    default_proven_theorems, CoreError, KernelDecision, KernelGate, KernelMode, KernelRequest,
    KernelStatus, OperationMode, RustMirrorGate,
};
use serde_json::{json, Value};

#[cfg(windows)]
const KERNEL_BINARY_NAMES: &[&str] = &["crunch-mouse-kernel.exe", "crunch-mouse-kernel"];

#[cfg(not(windows))]
const KERNEL_BINARY_NAMES: &[&str] = &["crunch-mouse-kernel", "crunch-mouse-kernel.exe"];

struct LeanProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    checks_total: u64,
    accepts: u64,
    rejects: u64,
    latencies_ms: Vec<f64>,
}

impl Drop for LeanProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Persistent warm stdio bridge to the Lean 4 formally verified kernel
/// (`crunch-mouse-kernel` / `crunch-mouse-kernel.exe`).
///
/// Keeps a single child process alive so every formal decision check runs in sub-millisecond time.
pub struct LeanKernelGate {
    binary_path: PathBuf,
    proc: Mutex<LeanProcess>,
}

impl LeanKernelGate {
    /// Spawns `binary_path`, performs a `health` handshake, and initializes `mode`.
    pub fn spawn(binary_path: PathBuf, mode: OperationMode) -> Result<Self, String> {
        let mut child = Command::new(&binary_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn Lean kernel '{}': {e}", binary_path.display()))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to open Lean kernel stdin".to_string())?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| "failed to open Lean kernel stdout".to_string())?,
        );

        let gate = Self {
            binary_path,
            proc: Mutex::new(LeanProcess {
                child,
                stdin,
                stdout,
                checks_total: 0,
                accepts: 0,
                rejects: 0,
                latencies_ms: Vec::new(),
            }),
        };

        let health = gate.raw_rpc(&json!({ "cmd": "health" }))?;
        if health.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(format!("Lean kernel health check failed: {health}"));
        }
        gate.reset(mode).map_err(|e| e.to_string())?;
        Ok(gate)
    }

    fn raw_rpc(&self, payload: &Value) -> Result<Value, String> {
        let mut guard = self
            .proc
            .lock()
            .map_err(|_| "Lean kernel mutex poisoned".to_string())?;
        writeln!(guard.stdin, "{payload}").map_err(|e| format!("kernel write: {e}"))?;
        guard
            .stdin
            .flush()
            .map_err(|e| format!("kernel flush: {e}"))?;
        let mut line = String::new();
        let n = guard
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("kernel read: {e}"))?;
        if n == 0 {
            return Err("Lean kernel process exited unexpectedly (EOF)".into());
        }
        serde_json::from_str(line.trim()).map_err(|e| format!("kernel JSON parse: {e} ({line})"))
    }
}

impl KernelGate for LeanKernelGate {
    fn mode(&self) -> KernelMode {
        KernelMode::Lean4
    }

    fn check_step(&self, req: &KernelRequest) -> Result<KernelDecision, CoreError> {
        let t0 = Instant::now();
        let payload = json!({
            "cmd": "check_step",
            "request": req,
        });

        let mut guard = self.proc.lock().map_err(|_| CoreError::BackendExecutionFailed {
            backend: "lean4_kernel".into(),
            message: "kernel mutex poisoned".into(),
        })?;
        writeln!(guard.stdin, "{payload}").map_err(|e| CoreError::BackendExecutionFailed {
            backend: "lean4_kernel".into(),
            message: format!("write failed: {e}"),
        })?;
        guard
            .stdin
            .flush()
            .map_err(|e| CoreError::BackendExecutionFailed {
                backend: "lean4_kernel".into(),
                message: format!("flush failed: {e}"),
            })?;

        let mut line = String::new();
        let n = guard
            .stdout
            .read_line(&mut line)
            .map_err(|e| CoreError::BackendExecutionFailed {
                backend: "lean4_kernel".into(),
                message: format!("read failed: {e}"),
            })?;
        if n == 0 {
            return Err(CoreError::BackendExecutionFailed {
                backend: "lean4_kernel".into(),
                message: "Lean kernel exited unexpectedly (EOF)".into(),
            });
        }
        let resp: Value =
            serde_json::from_str(line.trim()).map_err(|e| CoreError::BackendExecutionFailed {
                backend: "lean4_kernel".into(),
                message: format!("invalid JSON from Lean kernel: {e}"),
            })?;

        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            let err_msg = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown kernel error");
            return Err(CoreError::BackendExecutionFailed {
                backend: "lean4_kernel".into(),
                message: err_msg.to_string(),
            });
        }

        let decision = match resp.get("decision").and_then(Value::as_str) {
            Some("accept") => KernelDecision::Accept,
            Some("reject") => KernelDecision::Reject {
                reason: resp
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected_by_kernel")
                    .to_string(),
            },
            other => {
                return Err(CoreError::BackendExecutionFailed {
                    backend: "lean4_kernel".into(),
                    message: format!("unexpected kernel decision: {other:?}"),
                });
            }
        };

        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        guard.checks_total += 1;
        match decision {
            KernelDecision::Accept => guard.accepts += 1,
            KernelDecision::Reject { .. } => guard.rejects += 1,
        }
        if guard.latencies_ms.len() < 4096 {
            guard.latencies_ms.push(ms);
        }
        Ok(decision)
    }

    fn reset(&self, mode: OperationMode) -> Result<(), CoreError> {
        let mode_str = match mode {
            OperationMode::StrictIsolated => "STRICT_ISOLATED",
            OperationMode::Cooperative => "COOPERATIVE",
            OperationMode::Exclusive => "EXCLUSIVE",
        };
        let resp = self
            .raw_rpc(&json!({ "cmd": "reset", "mode": mode_str }))
            .map_err(|m| CoreError::BackendExecutionFailed {
                backend: "lean4_kernel".into(),
                message: m,
            })?;
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err(CoreError::BackendExecutionFailed {
                backend: "lean4_kernel".into(),
                message: format!("kernel reset failed: {resp}"),
            })
        }
    }

    fn status(&self) -> KernelStatus {
        let guard = self.proc.lock().unwrap();
        let (avg, p95) = compute_avg_p95(&guard.latencies_ms);
        KernelStatus {
            kernel_mode: KernelMode::Lean4,
            binary_path: Some(self.binary_path.display().to_string()),
            checks_total: guard.checks_total,
            accepts: guard.accepts,
            rejects: guard.rejects,
            avg_latency_ms: avg,
            p95_latency_ms: p95,
            proven_theorems: default_proven_theorems(),
            formal_guarantee_boundary: default_formal_guarantee_boundary(),
            os_runtime_boundary: default_os_runtime_boundary(),
        }
    }
}

/// Auto-discovers the compiled Lean 4 kernel binary via explicit path, `CRUNCH_MOUSE_KERNEL`,
/// sibling binary next to `current_exe()`, or workspace `kernel/.lake/build/bin/crunch-mouse-kernel[.exe]`.
pub fn discover_kernel_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    if let Ok(env_path) = std::env::var("CRUNCH_MOUSE_KERNEL") {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
    }

    let mut search_roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in KERNEL_BINARY_NAMES {
                let sibling = dir.join(name);
                if sibling.is_file() {
                    return Some(sibling);
                }
            }
            search_roots.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        search_roots.push(cwd);
    }

    for root in search_roots {
        let mut cur = Some(root.as_path());
        for _ in 0..8 {
            let Some(dir) = cur else { break };
            let bin_dir = dir.join("kernel").join(".lake").join("build").join("bin");
            for name in KERNEL_BINARY_NAMES {
                let candidate = bin_dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            cur = dir.parent();
        }
    }
    None
}

/// Constructs a `LeanKernelGate` if the compiled Lean 4 kernel binary is available,
/// otherwise falls back cleanly to `RustMirrorGate`.
pub fn build_kernel_gate(explicit: Option<&Path>, mode: OperationMode) -> Arc<dyn KernelGate> {
    if let Some(path) = discover_kernel_binary(explicit) {
        if let Ok(gate) = LeanKernelGate::spawn(path, mode) {
            return Arc::new(gate);
        }
    }
    Arc::new(RustMirrorGate::new(mode))
}
