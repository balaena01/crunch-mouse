//! Responsive stdio for the CLI. The synchronous embedding API remains available.
use std::collections::{HashSet, VecDeque};
use std::io::{self, BufRead, Read, Write};
use std::sync::{mpsc, Condvar, Mutex};
use std::thread;

use crunch_mouse_core::WindowId;
use crunch_mouse_runtime::{MouseRuntime, PlatformBackend};
use serde_json::Value;

use crate::server::{handle_jsonrpc_message, handle_queued_message, jsonrpc_error};

const PENDING_LIMIT: usize = 16;
// Four independent agents can slide at once (FR-002). This does not limit cursor count.
const WORKER_COUNT: usize = 4;
const MAX_LINE: usize = 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct Lane {
    agent: String,
    window: Option<WindowId>,
    cursor: Option<String>,
    waiting: bool,
    releasing: bool,
    agent_wide: bool,
    control: bool,
    generation: Option<(u64, u64)>,
}

impl Lane {
    fn for_request(request: &Value) -> Option<Self> {
        let tool = request.pointer("/params/name")?.as_str()?;
        // These are still global barriers. A stop arriving through another transport
        // or a native hotkey must invalidate an older queued reset/resume as well.
        if matches!(tool, "resume" | "emergency_stop") {
            return Some(Self {
                agent: request["params"]["arguments"]["agent_id"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                window: None,
                cursor: None,
                waiting: false,
                releasing: false,
                agent_wide: true,
                control: true,
                generation: None,
            });
        }
        if !crate::tools::is_action(tool)
            && !matches!(
                tool,
                "screenshot"
                    | "get_ui_tree"
                    | "acquire_window"
                    | "acquire_resource"
                    | "release_resource"
                    | "release_window"
                    | "unassign_window"
            )
        {
            return None;
        }
        let args = request.pointer("/params/arguments")?;
        let resource = matches!(tool, "acquire_resource" | "release_resource");
        let window = if resource
            && !matches!(
                args["resource_kind"].as_str(),
                Some("window" | "ui_element")
            ) {
            None
        } else {
            // All wire prefixes and leading zeroes represent the same native identity.
            Some(args["window_id"].as_str()?.parse().ok()?)
        };
        if tool == "screenshot" && matches!(args["target"].as_str(), Some("desktop" | "monitor")) {
            return None;
        }
        Some(Self {
            agent: args["agent_id"].as_str()?.into(),
            control: false,
            generation: None,
            window,
            cursor: args["cursor_id"].as_str().map(str::to_owned),
            waiting: tool == "acquire_resource",
            releasing: matches!(
                tool,
                "release_resource" | "release_window" | "unassign_window"
            ),
            agent_wide: window.is_none()
                || tool == "unassign_window"
                || args["lock_process"] == true,
        })
    }

    fn enqueue<B: PlatformBackend>(runtime: &MouseRuntime<B>, request: &Value) -> Option<Self> {
        let mut lane = Self::for_request(request)?;
        if !lane.releasing {
            lane.generation = Some(runtime.interruption_generation(&lane.agent));
        }
        Some(lane)
    }

    fn interrupted<B: PlatformBackend>(&self, runtime: &MouseRuntime<B>) -> bool {
        self.generation
            .is_some_and(|before| before != runtime.interruption_generation(&self.agent))
    }

    fn conflicts(a: &Option<Self>, b: &Option<Self>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => {
                // Allow only one lock waiter. Lock waits must not block
                // its release, even when the waiter refers to the same window.
                if a.control || b.control || (a.waiting && b.waiting) {
                    return true;
                }
                if a.agent != b.agent && ((a.waiting && b.releasing) || (b.waiting && a.releasing))
                {
                    return false;
                }
                (a.window.is_some() && a.window == b.window)
                    || (a.cursor.is_some() && a.cursor == b.cursor)
                    || (a.agent == b.agent && (a.agent_wide || b.agent_wide))
            }
            _ => true,
        }
    }
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<(Option<Lane>, Value)>,
    running: Vec<Option<Lane>>,
    disconnected: bool,
}

impl Queue {
    fn blocks_release(&self, earlier: &Option<Lane>, next: &Option<Lane>) -> bool {
        let (Some(earlier), Some(next)) = (earlier, next) else {
            return true;
        };
        // The waiter may already have queued an action on the window it does not
        // own yet. That action cannot run until the current owner releases it.
        !(next.releasing
            && !earlier.control
            && next.agent != earlier.agent
            && self.running.iter().flatten().any(|active| {
                active.waiting
                    && active.agent == earlier.agent
                    && active.window == next.window
                    && active.window == earlier.window
            }))
    }

    fn take(&mut self) -> Option<(Option<Lane>, Value)> {
        // Global changes (registration, handoff, reset) are barriers. Independent windows
        // may overlap, but no request can overtake a conflicting request.
        let index = self.pending.iter().enumerate().position(|(i, (lane, _))| {
            !self.running.iter().any(|a| Lane::conflicts(a, lane))
                && !self
                    .pending
                    .iter()
                    .take(i)
                    .any(|(a, _)| Lane::conflicts(a, lane) && self.blocks_release(a, lane))
        })?;
        let job = self.pending.remove(index)?;
        self.running.push(job.0.clone());
        Some(job)
    }
}

fn is_stop(request: &Value) -> bool {
    request["method"] == "tools/call"
        && request["params"]["name"] == "emergency_stop"
        && request["params"]["arguments"]["reset"] != true
}

/// Read stop requests even when a window is busy. Only the writer thread touches stdout.
pub fn serve_stdio_responsive<B: PlatformBackend, R: BufRead, W: Write + Send>(
    runtime: &MouseRuntime<B>,
    mut reader: R,
    mut writer: W,
) -> io::Result<()> {
    let shared = (Mutex::new(Queue::default()), Condvar::new());
    let mut agents = HashSet::new();
    let result = thread::scope(|scope| {
        let (out, replies) = mpsc::sync_channel::<Value>(PENDING_LIMIT + 2);
        let writer_thread = scope.spawn(move || -> io::Result<()> {
            for reply in replies {
                if let Err(e) = writeln!(writer, "{reply}").and_then(|_| writer.flush()) {
                    runtime.emergency_stop("Output closed / 出力が切断されました");
                    return Err(e);
                }
            }
            Ok(())
        });
        for _ in 0..WORKER_COUNT {
            let shared = &shared;
            let out = out.clone();
            scope.spawn(move || loop {
                    let (lane, reply) = {
                        let mut queue = shared.0.lock().unwrap();
                        let (lane, request) = loop {
                            if queue.disconnected {
                                return;
                            }
                            if let Some(job) = queue.take() {
                                break job;
                            }
                            queue = shared.1.wait(queue).unwrap();
                        };
                        // Even reset and resume recheck the original generation at commit.
                        // Keep the reader free to interrupt a worker waiting on the kernel.
                        drop(queue);
                        let reply = if lane.as_ref().is_some_and(|l| l.interrupted(runtime)) {
                            Some(jsonrpc_error(
                                request["id"].clone(),
                                -32001,
                                "Interrupted in queue. Not sent. / 待機中に中断したため送信しませんでした。",
                            ))
                        } else {
                            handle_queued_message(
                                runtime,
                                &request,
                                lane.as_ref().and_then(|l| l.generation),
                            )
                        };
                        (lane, reply)
                    };
                    if let Some(value) = reply {
                        if out.send(value).is_err() {
                            return;
                        }
                    }
                    shared.0.lock().unwrap().running.retain(|key| *key != lane);
                    shared.1.notify_all();
                });
        }
        let read_result = (|| -> io::Result<()> {
            let mut line = String::new();
            loop {
                line.clear();
                let n = (&mut reader)
                    .take((MAX_LINE + 1) as u64)
                    .read_line(&mut line)?;
                if n == 0 {
                    break;
                }
                if n > MAX_LINE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Request too large / 要求サイズ超過",
                    ));
                }
                if line.trim().is_empty() {
                    continue;
                }
                let msg: Value = match serde_json::from_str(&line) {
                    Ok(msg) => msg,
                    Err(_) => {
                        send_control(
                            &out,
                            jsonrpc_error(Value::Null, -32700, "Parse error / 解析エラー"),
                        )?;
                        continue;
                    }
                };
                if msg.get("id").is_none() {
                    continue;
                }
                if matches!(
                    msg["method"].as_str(),
                    Some("initialize" | "ping" | "tools/list")
                ) {
                    if let Some(reply) = handle_jsonrpc_message(runtime, &msg) {
                        send_control(&out, reply)?;
                    }
                    continue;
                }
                let args = &msg["params"]["arguments"];
                let stop = is_stop(&msg);
                let pause = msg["method"] == "tools/call"
                    && msg["params"]["name"] == "pause"
                    && args["agent_id"].is_string();
                if stop || pause {
                    // No earlier queued reset or resume may silently undo this interrupt.
                    let mut queue = shared.0.lock().unwrap();
                    let response = handle_jsonrpc_message(runtime, &msg);
                    let cancelled: Vec<_> = queue.pending.drain(..).collect();
                    let mut skipped = Vec::new();
                    for job in cancelled {
                        if stop
                            || ["agent_id", "from_agent_id", "to_agent_id"]
                                .iter()
                                .any(|key| job.1["params"]["arguments"][*key] == args["agent_id"])
                        {
                            skipped.push(job.1);
                        } else {
                            queue.pending.push_back(job);
                        }
                    }
                    drop(queue);
                    shared.1.notify_all();
                    if let Some(reply) = response {
                        send_control(&out, reply)?;
                    }
                    for job in skipped {
                        send_control(
                            &out,
                            jsonrpc_error(
                                job["id"].clone(),
                                -32001,
                                "Cancelled before dispatch / 送信前に中止しました",
                            ),
                        )?;
                    }
                    continue;
                }
                let mut queue = shared.0.lock().unwrap();
                if queue.pending.len() >= PENDING_LIMIT {
                    drop(queue);
                    send_control(
                        &out,
                        jsonrpc_error(
                            msg["id"].clone(),
                            -32002,
                            "Queue full. Not sent. / 待ち行列が満杯のため送信しませんでした。",
                        ),
                    )?;
                    continue;
                }
                if msg["method"] == "tools/call" {
                    for key in ["agent_id", "from_agent_id", "to_agent_id"] {
                        if let Some(id) = args[key].as_str() {
                            agents.insert(id.to_string());
                        }
                    }
                }
                queue.pending.push_back((Lane::enqueue(runtime, &msg), msg));
                shared.1.notify_all();
            }
            Ok(())
        })();
        let busy = {
            let mut queue = shared.0.lock().unwrap();
            queue.disconnected = true;
            queue.pending.clear();
            !queue.running.is_empty()
        };
        shared.1.notify_all();
        if busy {
            runtime.emergency_stop("Client disconnected / クライアントが切断されました");
        }
        drop(out);
        let written = writer_thread
            .join()
            .map_err(|_| io::Error::other("Writer stopped / 出力停止"))?;
        read_result.and(written)
    });
    for agent in agents {
        runtime.cleanup_agent(&agent, "mcp_stdio_disconnect");
    }
    result
}

fn send_control(out: &mpsc::SyncSender<Value>, reply: Value) -> io::Result<()> {
    out.try_send(reply).map_err(|_| {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            "Output unavailable / 応答を書き込めません",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crunch_mouse_core::{LockMode, LockWaitPolicy, ResourceKind};
    use crunch_mouse_runtime::{RuntimeConfig, StubPlatformBackend};
    use serde_json::json;
    use std::time::Duration;

    struct Pipe(mpsc::Receiver<String>);
    impl Read for Pipe {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let Ok(line) = self.0.recv() else {
                return Ok(0);
            };
            bytes[..line.len()].copy_from_slice(line.as_bytes());
            Ok(line.len())
        }
    }

    struct Replies(Vec<u8>, mpsc::Sender<Value>);
    impl Write for Replies {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if !self.0.is_empty() {
                self.1
                    .send(serde_json::from_slice(&self.0).unwrap())
                    .unwrap();
                self.0.clear();
            }
            Ok(())
        }
    }

    #[test]
    fn priority_stop_interrupts_wait_and_cancels_older_reset() {
        let rt = MouseRuntime::with_backend(
            StubPlatformBackend::new("fixture"),
            RuntimeConfig {
                enable_hotkey: false,
                enable_overlay: false,
                enable_human_monitor: false,
                disable_lean_kernel: true,
                ..Default::default()
            },
        );
        rt.acquire_resource(
            "holder",
            ResourceKind::AppSession {
                app_name: "mock".into(),
            },
            LockMode::ExclusiveWrite,
            LockWaitPolicy::FailFast,
        )
        .unwrap();
        let (input, lines) = mpsc::channel();
        let (output, replies) = mpsc::channel();
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                serve_stdio_responsive(
                    &rt,
                    io::BufReader::new(Pipe(lines)),
                    Replies(Vec::new(), output),
                )
            });
            let call = |id: u64, tool: &str, args: Value| {
                let msg = json!({"id":id, "jsonrpc":"2.0", "method":"tools/call",
                    "params":{"name":tool, "arguments":args}});
                input.send(format!("{msg}\n")).unwrap();
            };
            call(
                1,
                "acquire_resource",
                json!({"agent_id":"waiting", "resource_kind":"app_session",
                "app_name":"mock", "wait_timeout_ms":5000}),
            );
            thread::sleep(Duration::from_millis(15));
            call(2, "emergency_stop", json!({"reset":true}));
            call(3, "emergency_stop", json!({"reason":"fixture"}));
            let mut received = Vec::new();
            for _ in 0..3 {
                received.push(replies.recv_timeout(Duration::from_secs(1)).unwrap());
            }
            assert!(received
                .iter()
                .any(|r| r["id"] == 2 && r["error"]["code"] == -32001));
            assert!(received
                .iter()
                .any(|r| r["id"] == 3 && r["result"].is_object()));
            assert!(rt.is_emergency_stopped());
            drop(input);
            server.join().unwrap().unwrap();
        });
    }

    fn job(agent: &str, window: &str) -> (Option<Lane>, Value) {
        let msg = json!({"method":"tools/call", "params":{"name":"click",
            "arguments":{"agent_id":agent, "window_id":format!("win:{window}:2:3")}}});
        (Lane::for_request(&msg), msg)
    }

    fn register_window(rt: &MouseRuntime<StubPlatformBackend>, hwnd: u64, title: &str) -> WindowId {
        use crunch_mouse_core::{BackendKind, RectI32, WindowInfo};
        let id = WindowId::new(hwnd, 2, 3);
        rt.backend().register_window(WindowInfo {
            window_id: id,
            canonical_id: id.canonical(),
            hwnd,
            pid: id.pid,
            process_start_time_100ns: id.process_start_time_100ns,
            app_name: "fixture".into(),
            class_name: "fake".into(),
            title: title.into(),
            visible: true,
            minimized: false,
            window_rect: RectI32::new(0, 0, 80, 60),
            client_rect: RectI32::new(0, 0, 80, 60),
            owner_agent: None,
            available_backends: vec![BackendKind::AppAdapter],
            dpi: 96,
            is_elevated: Some(false),
        });
        id
    }

    #[test]
    fn four_independent_slides_overlap_and_stop_before_dispatch() {
        let rt = MouseRuntime::with_backend(
            StubPlatformBackend::new("fixture"),
            RuntimeConfig::default(),
        );
        let (input, lines) = mpsc::channel();
        let (output, replies) = mpsc::channel();
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                serve_stdio_responsive(
                    &rt,
                    io::BufReader::new(Pipe(lines)),
                    Replies(Vec::new(), output),
                )
            });
            let mut moves = Vec::new();
            for id in 1..=4 {
                let agent = format!("run-{id}");
                let window = register_window(&rt, id, "same title");
                let (cursor, _) = rt
                    .assign_window(&agent, window, None, None, None, None, true)
                    .unwrap();
                moves.push(json!({"id":id,"jsonrpc":"2.0","method":"tools/call",
                    "params":{"name":"move","arguments":{"agent_id":agent,
                    "window_id":window.canonical(),"cursor_id":cursor.cursor_id,
                    "x":id,"y":5,"duration_ms":3000}}}));
            }
            for msg in moves {
                input.send(format!("{msg}\n")).unwrap();
            }
            // Inspect the runtime directly: get_state on stdio is itself a barrier.
            // All four must leave the center before any reaches its destination.
            let deadline = std::time::Instant::now() + Duration::from_secs(6);
            loop {
                let state = rt.get_state();
                if state.cursors.len() == 4
                    && state
                        .cursors
                        .iter()
                        .all(|c| c.visible && c.position.x < 40 && c.position.x > 4)
                {
                    break;
                }
                assert!(
                    replies.try_recv().is_err(),
                    "a move finished before all started"
                );
                assert!(std::time::Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
            let stop = json!({"id":5,"jsonrpc":"2.0","method":"tools/call",
                "params":{"name":"emergency_stop","arguments":{"reason":"fixture"}}});
            input.send(format!("{stop}\n")).unwrap();
            let mut ids = HashSet::new();
            for _ in 0..5 {
                let r = replies.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(ids.insert(r["id"].as_u64().unwrap()));
                if r["id"] == 5 {
                    assert_ne!(r["result"]["isError"], true);
                } else {
                    assert_eq!(r["result"]["isError"], true);
                }
            }
            assert!(rt.is_emergency_stopped());
            assert!(rt.get_state().cursors.iter().all(|c| c.position.x > 4));
            drop(input);
            server.join().unwrap().unwrap();
        });
        let state = rt.get_state();
        assert!(state.cursors.is_empty());
        assert!(state.locks.is_empty());
        assert!(state.window_owners.is_empty());
    }

    #[test]
    fn same_agent_can_use_an_independent_window_while_verifying_the_first() {
        use crunch_mouse_core::{
            AdapterInfo, AllowedOp, AppAdapter, BackendKind, CoreError, ExecutionOutcome,
            InputAction, SideEffectReport, VerificationStatus, WindowInfo,
        };
        use std::sync::Arc;
        use std::time::Instant;

        struct Fixture(mpsc::Sender<(u64, i32)>);
        impl AppAdapter for Fixture {
            fn info(&self) -> AdapterInfo {
                AdapterInfo {
                    adapter_id: "fake".into(),
                    name: "fixture".into(),
                    endpoint: None,
                    matched_apps: vec!["fixture".into()],
                    non_interfering: true,
                    supported_ops: vec![AllowedOp::Click],
                    semantic_actions: vec![],
                }
            }

            fn execute(
                &self,
                w: &WindowInfo,
                action: &InputAction,
            ) -> Result<ExecutionOutcome, CoreError> {
                let InputAction::Click { x, .. } = action else {
                    unreachable!()
                };
                self.0.send((w.hwnd, *x)).unwrap();
                Ok(ExecutionOutcome {
                    backend: BackendKind::AppAdapter,
                    dispatched: true,
                    verification: VerificationStatus::Verified {
                        evidence: "fixture".into(),
                    },
                    side_effects: SideEffectReport {
                        dispatched_to_target: true,
                        ..Default::default()
                    },
                    latency_ms: 0.0,
                    diff: None,
                })
            }
        }
        let rt = MouseRuntime::with_backend(
            StubPlatformBackend::new("fixture"),
            RuntimeConfig {
                enable_hotkey: false,
                enable_overlay: false,
                enable_human_monitor: false,
                disable_lean_kernel: true,
                ..Default::default()
            },
        );
        let (sent, clicks) = mpsc::channel();
        rt.register_adapter(Arc::new(Fixture(sent)));
        let register = |hwnd, title: &str| register_window(&rt, hwnd, title);
        let bind = |id| {
            let cursor = rt.create_cursor("a", None, None, None).unwrap().cursor_id;
            rt.acquire_window("a", id, Some(&cursor)).unwrap();
            cursor
        };
        let first = bind(register(1, "pending"));
        let same = bind(WindowId::new(1, 2, 3));
        let other = bind(register(2, "ready"));
        let (input, lines) = mpsc::channel();
        let (output, replies) = mpsc::channel();
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                serve_stdio_responsive(
                    &rt,
                    io::BufReader::new(Pipe(lines)),
                    Replies(Vec::new(), output),
                )
            });
            let call = |id: i32, cursor: &str, window: &str| {
                let mut args =
                    json!({"agent_id":"a","cursor_id":cursor,"window_id":window,"x":id,"y":5});
                if id == 1 {
                    args["expect"] = json!({"kind":"title_equals","value":"done"});
                    args["timeout_ms"] = json!(2500);
                }
                let msg = json!({"id":id,"jsonrpc":"2.0","method":"tools/call",
                    "params":{"name":"click","arguments":args}});
                input.send(format!("{msg}\n")).unwrap();
            };
            let timeout = Duration::from_secs(1);
            call(1, &first, "win:1:2:3");
            assert_eq!(clicks.recv_timeout(timeout).unwrap(), (1, 1));
            call(2, &same, "x11:0001:2:3");
            let start = Instant::now();
            call(3, &other, "win:2:2:3");
            assert_eq!(clicks.recv_timeout(timeout).unwrap(), (2, 3));
            let reply = replies.recv_timeout(timeout).unwrap();
            assert_eq!(reply["id"], 3);
            assert_ne!(reply["result"]["isError"], true);
            println!(
                "independent reply during pending verification: {} us",
                start.elapsed().as_micros()
            );
            assert!(clicks.try_recv().is_err());
            register(1, "done");
            assert_eq!(clicks.recv_timeout(timeout).unwrap(), (1, 2));
            for id in [1, 2] {
                let reply = replies.recv_timeout(timeout).unwrap();
                assert_eq!(reply["id"], id);
                assert_ne!(reply["result"]["isError"], true);
                if id == 1 {
                    assert!(reply.to_string().contains("Expected state observed"));
                }
            }
            drop(input);
            server.join().unwrap().unwrap();
        });
    }

    #[test]
    fn queued_input_expires_across_a_pause_even_after_resume() {
        let rt = MouseRuntime::with_backend(
            StubPlatformBackend::new("fixture"),
            RuntimeConfig {
                enable_hotkey: false,
                enable_overlay: false,
                enable_human_monitor: false,
                disable_lean_kernel: true,
                ..Default::default()
            },
        );
        rt.create_cursor("first", None, None, None).unwrap();
        let first = Lane::enqueue(&rt, &job("first", "1").1).unwrap();
        let other = Lane::enqueue(&rt, &job("other", "2").1).unwrap();
        let reset = Lane::enqueue(
            &rt,
            &json!({"params":{"name":"emergency_stop","arguments":{"reset":true}}}),
        )
        .unwrap();
        rt.pause("first");
        rt.resume("first").unwrap();
        assert!(first.interrupted(&rt));
        assert!(!other.interrupted(&rt));
        rt.emergency_stop("fixture");
        assert!(reset.interrupted(&rt));
        rt.try_reset_emergency_stop().unwrap();
        assert!(other.interrupted(&rt));
    }

    #[test]
    fn dequeued_control_cannot_clear_a_newer_interrupt() {
        let rt = MouseRuntime::with_backend(
            StubPlatformBackend::new("fixture"),
            RuntimeConfig {
                enable_hotkey: false,
                enable_overlay: false,
                enable_human_monitor: false,
                disable_lean_kernel: true,
                ..Default::default()
            },
        );
        rt.create_cursor("a", None, None, None).unwrap();
        for (name, args) in [
            ("resume", json!({"agent_id":"a"})),
            ("emergency_stop", json!({"reset":true})),
        ] {
            let msg = json!({"id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args}});
            let job = Lane::enqueue(&rt, &msg).unwrap();
            assert!(!job.interrupted(&rt));
            // Simulate a second transport interrupting after dequeue and before commit.
            if name == "resume" {
                rt.pause("a");
            } else {
                rt.emergency_stop("fixture");
            }
            let stale = handle_queued_message(&rt, &msg, job.generation).unwrap();
            assert_eq!(stale["result"]["isError"], true);
            if name == "resume" {
                assert!(rt.wait_for_agent("a", Duration::ZERO).is_err());
            } else {
                assert!(rt.is_emergency_stopped());
            }
            let fresh = handle_jsonrpc_message(&rt, &msg).unwrap();
            assert_ne!(fresh["result"]["isError"], true);
            assert!(rt.wait_for_agent("a", Duration::ZERO).is_ok());
        }
    }

    #[test]
    fn scheduler_preserves_order_and_reset_barriers() {
        let mut queue = Queue::default();
        queue
            .pending
            .extend([job("a", "1"), job("b", "1"), job("c", "2")]);
        queue.pending.push_back((None, Value::Null));
        queue.pending.push_back(job("d", "3"));
        assert_eq!(queue.take().unwrap().0.unwrap().agent, "a");
        assert_eq!(queue.take().unwrap().0.unwrap().agent, "c");
        assert!(queue.take().is_none());
        queue.running.clear();
        assert_eq!(queue.take().unwrap().0.unwrap().agent, "b");
        assert!(queue.take().is_none());
        queue.running.clear();
        assert!(queue.take().unwrap().0.is_none());
        assert!(queue.take().is_none());
        let mut stop =
            json!({"method":"tools/call", "params":{"name":"emergency_stop","arguments":{}}});
        assert!(is_stop(&stop));
        stop["params"]["arguments"]["reset"] = json!(true);
        assert!(!is_stop(&stop));
    }

    #[test]
    fn scheduler_allows_the_holder_to_release_the_waited_window() {
        for release in ["release_resource", "release_window", "unassign_window"] {
            let mut queue = Queue::default();
            for (agent, name) in [("pending", "acquire_resource"), ("holder", release)] {
                let msg = json!({"method":"tools/call", "params":{"name":name,
                    "arguments":{"agent_id":agent, "window_id":"win:1:2:3","resource_kind":"window"}}});
                queue.pending.push_back((Lane::for_request(&msg), msg));
                if agent == "pending" {
                    queue.pending.push_back(job("pending", "1"));
                }
            }
            assert!(queue.take().unwrap().0.unwrap().waiting);
            assert_eq!(queue.take().unwrap().0.unwrap().agent, "holder");
            assert!(queue.take().is_none());
            queue.running.clear();
            assert_eq!(queue.take().unwrap().0.unwrap().agent, "pending");
        }
    }
}
