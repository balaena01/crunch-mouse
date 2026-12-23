//! Responsive stdio for the CLI. The synchronous embedding API remains available.
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, Read, Write};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;

use crunch_mouse_core::WindowId;
use crunch_mouse_runtime::{
    MouseRuntime, OwnerGenCheck, PlatformBackend, QueuedContext, MAX_CONCURRENT_WAITS,
};
use serde_json::{json, Value};

use crate::server::{handle_jsonrpc_message, handle_queued_message_with_context, jsonrpc_error};

const PENDING_LIMIT: usize = 16;
// Four independent agents can slide at once (FR-002). This does not limit cursor count.
const WORKER_COUNT: usize = 4;
const MAX_LINE: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcquireSlotState {
    Pending,
    Acquired(u64),
    Failed,
}

type AcquireSlot = Arc<Mutex<AcquireSlotState>>;

#[derive(Clone)]
enum OwnerGenExpectation {
    Fixed(u64),
    FromAcquire(AcquireSlot),
    Unowned,
    #[allow(dead_code)]
    Unchecked,
}

#[derive(Clone)]
struct JobOwnershipMeta {
    publishes: Option<(String, WindowId, AcquireSlot)>,
    #[allow(dead_code)]
    clears: Option<(String, WindowId)>,
    expects: OwnerGenExpectation,
    wait_key: Option<(String, WindowId)>,
}

impl Default for JobOwnershipMeta {
    fn default() -> Self {
        Self {
            publishes: None,
            clears: None,
            expects: OwnerGenExpectation::Unchecked,
            wait_key: None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Lane {
    agent: String,
    window: Option<WindowId>,
    cursor: Option<String>,
    waiting: bool,
    wait_until: bool,
    releasing: bool,
    agent_wide: bool,
    control: bool,
    generation: Option<(u64, u64)>,
}

fn is_read_only_barrier(request: &Value) -> bool {
    let Some(tool) = request.pointer("/params/name").and_then(Value::as_str) else {
        return false;
    };
    matches!(
        tool,
        "get_state"
            | "list_windows"
            | "get_kernel_status"
            | "get_events"
            | "get_audit_log"
            | "get_locks"
            | "list_adapters"
            | "list_dialogs"
            | "get_capabilities"
    )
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
                wait_until: false,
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
                    | "wait_until"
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
            wait_until: tool == "wait_until",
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
                // `wait_until` never blocks release/unassign (same or different agent),
                // and never blocks another `wait_until` in the Lane layer.
                if (a.wait_until && b.releasing)
                    || (b.wait_until && a.releasing)
                    || (a.wait_until && b.wait_until)
                {
                    return false;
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

struct QueuedJob {
    lane: Option<Lane>,
    meta: JobOwnershipMeta,
    request: Value,
    read_only_barrier: bool,
}

impl QueuedJob {
    fn from_lane_and_request(lane: Option<Lane>, meta: JobOwnershipMeta, request: Value) -> Self {
        let read_only_barrier = lane.is_none() && is_read_only_barrier(&request);
        Self {
            lane,
            meta,
            request,
            read_only_barrier,
        }
    }

    /// Must only be called under `Queue` lock (`queue -> AcquireSlot`).
    fn is_pending_acquire(&self) -> bool {
        matches!(
            &self.meta.expects,
            OwnerGenExpectation::FromAcquire(slot)
                if *slot.lock().unwrap() == AcquireSlotState::Pending
        )
    }
}

type RunningJob = (u64, Option<Lane>, Option<(String, WindowId)>);

#[derive(Default)]
struct Queue {
    next_job_id: u64,
    pending: VecDeque<QueuedJob>,
    running: Vec<RunningJob>,
    latest_acquire: HashMap<(String, WindowId), AcquireSlot>,
    disconnected: bool,
}

/// Single finalization helper for acquire slots on every exit path.
/// Lock order: `queue (shared.0) -> AcquireSlot`.
fn finalize_acquire_slot(queue: &mut Queue, meta: &JobOwnershipMeta, outcome: AcquireSlotState) {
    if let Some((ref agent, wid, ref slot)) = meta.publishes {
        {
            let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
            if *st == AcquireSlotState::Pending {
                *st = outcome;
            }
        }
        let key = (agent.clone(), wid);
        if queue
            .latest_acquire
            .get(&key)
            .is_some_and(|cur| Arc::ptr_eq(cur, slot))
        {
            queue.latest_acquire.remove(&key);
        }
    }
}

fn parse_wait_key(request: &Value) -> Option<(String, WindowId)> {
    if request.pointer("/params/name").and_then(Value::as_str) != Some("wait_until") {
        return None;
    }
    let args = request.pointer("/params/arguments")?;
    let agent = args["agent_id"].as_str().filter(|s| !s.trim().is_empty())?;
    let wid: WindowId = args["window_id"].as_str()?.parse().ok()?;
    Some((agent.to_string(), wid))
}

/// Builds `JobOwnershipMeta` under `Queue` lock (`queue -> state`).
fn build_job_ownership_meta<B: PlatformBackend>(
    queue: &mut Queue,
    runtime: &MouseRuntime<B>,
    request: &Value,
) -> JobOwnershipMeta {
    let mut meta = JobOwnershipMeta::default();
    let Some(tool) = request.pointer("/params/name").and_then(Value::as_str) else {
        return meta;
    };
    let Some(args) = request.pointer("/params/arguments") else {
        return meta;
    };
    let wid_opt: Option<WindowId> = args["window_id"].as_str().and_then(|s| s.parse().ok());

    match tool {
        "acquire_window" | "assign_window" => {
            if let (Some(agent), Some(wid)) = (
                args["agent_id"].as_str().filter(|s| !s.trim().is_empty()),
                wid_opt,
            ) {
                let slot = Arc::new(Mutex::new(AcquireSlotState::Pending));
                queue
                    .latest_acquire
                    .insert((agent.to_string(), wid), Arc::clone(&slot));
                meta.publishes = Some((agent.to_string(), wid, slot));
            }
        }
        "acquire_resource" => {
            let is_win = args["resource_kind"].as_str() == Some("window");
            let is_excl = matches!(
                args["lock_mode"].as_str(),
                None | Some("exclusive_write")
            );
            if is_win && is_excl {
                if let (Some(agent), Some(wid)) = (
                    args["agent_id"].as_str().filter(|s| !s.trim().is_empty()),
                    wid_opt,
                ) {
                    let slot = Arc::new(Mutex::new(AcquireSlotState::Pending));
                    queue
                        .latest_acquire
                        .insert((agent.to_string(), wid), Arc::clone(&slot));
                    meta.publishes = Some((agent.to_string(), wid, slot));
                }
            }
        }
        "handoff_window" => {
            if let Some(wid) = wid_opt {
                if let Some(from_agent) = args["from_agent_id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                {
                    queue.latest_acquire.remove(&(from_agent.to_string(), wid));
                    meta.clears = Some((from_agent.to_string(), wid));
                }
                if let Some(to_agent) = args["to_agent_id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                {
                    let slot = Arc::new(Mutex::new(AcquireSlotState::Pending));
                    queue
                        .latest_acquire
                        .insert((to_agent.to_string(), wid), Arc::clone(&slot));
                    meta.publishes = Some((to_agent.to_string(), wid, slot));
                }
            }
        }
        "release_window" | "unassign_window" => {
            if let (Some(agent), Some(wid)) = (
                args["agent_id"].as_str().filter(|s| !s.trim().is_empty()),
                wid_opt,
            ) {
                queue.latest_acquire.remove(&(agent.to_string(), wid));
                meta.clears = Some((agent.to_string(), wid));
            }
        }
        "release_resource" => {
            if args["resource_kind"].as_str() == Some("window") {
                if let (Some(agent), Some(wid)) = (
                    args["agent_id"].as_str().filter(|s| !s.trim().is_empty()),
                    wid_opt,
                ) {
                    queue.latest_acquire.remove(&(agent.to_string(), wid));
                    meta.clears = Some((agent.to_string(), wid));
                }
            }
        }
        _ if crate::tools::is_action(tool) || tool == "wait_until" => {
            if let (Some(agent), Some(wid)) = (
                args["agent_id"].as_str().filter(|s| !s.trim().is_empty()),
                wid_opt,
            ) {
                let key = (agent.to_string(), wid);
                if tool == "wait_until" {
                    meta.wait_key = Some(key.clone());
                }
                if let Some(slot) = queue.latest_acquire.get(&key) {
                    meta.expects = OwnerGenExpectation::FromAcquire(Arc::clone(slot));
                } else {
                    let (owner, gen) = runtime.owner_and_generation(wid);
                    if owner.as_deref() == Some(agent) {
                        meta.expects = OwnerGenExpectation::Fixed(gen);
                    } else {
                        meta.expects = OwnerGenExpectation::Unowned;
                    }
                }
            }
        }
        _ => {}
    }
    meta
}

impl Queue {
    /// Finalizes a finished (or unwinding) running job's acquire slot and removes its unique
    /// `job_id` from `running`. Lock order: caller holds `queue (shared.0)` (`queue -> AcquireSlot`).
    fn finish_job(
        &mut self,
        job_id: u64,
        meta: &JobOwnershipMeta,
        outcome: AcquireSlotState,
    ) {
        finalize_acquire_slot(self, meta, outcome);
        self.running.retain(|(id, _, _)| *id != job_id);
    }

    fn has_active_wait_on(&self, wid: WindowId) -> bool {
        self.running.iter().any(|(_, lane, _)| {
            lane.as_ref()
                .is_some_and(|l| l.wait_until && l.window == Some(wid))
        })
    }

    fn blocks_release(&self, earlier: &QueuedJob, next: &QueuedJob) -> bool {
        let Some(ref next_lane) = next.lane else {
            return true;
        };
        if !next_lane.releasing {
            return true;
        }
        // 1. Existing resource-waiter rule: holder can release a window waited on by another agent.
        if let Some(ref earlier_lane) = earlier.lane {
            if !earlier_lane.control
                && next_lane.agent != earlier_lane.agent
                && self.running.iter().any(|(_, active, _)| {
                    active.as_ref().is_some_and(|a| {
                        a.waiting
                            && a.agent == earlier_lane.agent
                            && a.window == next_lane.window
                            && a.window == earlier_lane.window
                    })
                })
            {
                return false;
            }
        }
        // 2. Active `wait_until(W)` rule: release/unassign of `W` overtakes pending non-control
        //    actions on `W` (which are then cancelled) and read-only global query barriers.
        if let Some(w) = next_lane.window {
            if self.has_active_wait_on(w) {
                if let Some(ref earlier_lane) = earlier.lane {
                    if !earlier_lane.control
                        && !earlier_lane.releasing
                        && earlier_lane.window == Some(w)
                    {
                        return false;
                    }
                } else if earlier.read_only_barrier {
                    return false;
                }
            }
        }
        true
    }

    fn take(&mut self) -> Option<(u64, QueuedJob, Vec<Value>)> {
        // Global changes (registration, handoff, reset) are barriers. Independent windows
        // may overlap, but no request can overtake a conflicting request.
        let index = self.pending.iter().enumerate().position(|(i, job)| {
            !job.is_pending_acquire()
                && !self
                    .running
                    .iter()
                    .any(|(_, a, _)| Lane::conflicts(a, &job.lane))
                && !self
                    .pending
                    .iter()
                    .take(i)
                    .any(|earlier| {
                        Lane::conflicts(&earlier.lane, &job.lane)
                            && self.blocks_release(earlier, job)
                    })
        })?;
        let job = self.pending.remove(index)?;

        // When a release overtakes earlier pending operations on the same (agent, window),
        // cancel those overtaken operations immediately so a subsequent re-acquire can never run them.
        let mut overtaken = Vec::new();
        if let Some(ref nl) = job.lane {
            if nl.releasing {
                if let Some(w) = nl.window {
                    let drained: Vec<_> = self.pending.drain(..).collect();
                    let mut remaining = VecDeque::with_capacity(drained.len());
                    for (pos, earlier) in drained.into_iter().enumerate() {
                        let should_cancel = pos < index
                            && earlier.lane.as_ref().is_some_and(|el| {
                                !el.control
                                    && !el.releasing
                                    && el.agent == nl.agent
                                    && el.window == Some(w)
                            });
                        if should_cancel {
                            finalize_acquire_slot(self, &earlier.meta, AcquireSlotState::Failed);
                            overtaken.push(earlier.request);
                        } else {
                            remaining.push_back(earlier);
                        }
                    }
                    self.pending = remaining;
                }
            }
        }

        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);
        self.running
            .push((job_id, job.lane.clone(), job.meta.wait_key.clone()));
        Some((job_id, job, overtaken))
    }

    fn wait_limit_conflict<B: PlatformBackend>(
        &self,
        runtime: &MouseRuntime<B>,
        agent: &str,
        wid: WindowId,
    ) -> bool {
        let key = (agent.to_string(), wid);
        if self
            .pending
            .iter()
            .any(|j| j.meta.wait_key.as_ref() == Some(&key))
            || self
                .running
                .iter()
                .any(|(_, _, wk)| wk.as_ref() == Some(&key))
            || runtime.has_active_wait(agent, wid)
        {
            return true;
        }
        let mut union: HashSet<(String, WindowId)> = HashSet::new();
        for j in &self.pending {
            if let Some(ref wk) = j.meta.wait_key {
                union.insert(wk.clone());
            }
        }
        for (_, _, wk) in &self.running {
            if let Some(ref wk) = wk {
                union.insert(wk.clone());
            }
        }
        for wk in runtime.active_wait_keys() {
            union.insert(wk);
        }
        union.len() >= MAX_CONCURRENT_WAITS
    }
}

fn is_stop(request: &Value) -> bool {
    request["method"] == "tools/call"
        && request["params"]["name"] == "emergency_stop"
        && request["params"]["arguments"]["reset"] != true
}

fn wait_limit_error_response(id: Value) -> Value {
    let err = json!({
        "error_code": "wait_limit_exceeded",
        "error": "Concurrent wait_until limit reached. / wait_until の同時実行上限に達しました。"
    });
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": err.to_string() }],
            "isError": true
        }
    })
}

/// RAII guard guaranteeing `Queue::finish_job` and `Condvar::notify_all` run on both normal
/// completion and unwinding panics. Always constructed in the worker loop and dropped BEFORE
/// sending the reply, and AFTER any inner `ActiveWaitGuard` or `state` lock is dropped
/// (preserving strict lock order `queue -> AcquireSlot`).
struct RunningJobGuard<'a> {
    shared: &'a (Mutex<Queue>, Condvar),
    job_id: u64,
    meta: &'a JobOwnershipMeta,
    outcome: AcquireSlotState,
}

impl<'a> RunningJobGuard<'a> {
    fn new(
        shared: &'a (Mutex<Queue>, Condvar),
        job_id: u64,
        meta: &'a JobOwnershipMeta,
    ) -> Self {
        Self {
            shared,
            job_id,
            meta,
            outcome: AcquireSlotState::Failed,
        }
    }

    fn set_acquired_gen(&mut self, gen: Option<u64>) {
        self.outcome = match gen {
            Some(g) => AcquireSlotState::Acquired(g),
            None => AcquireSlotState::Failed,
        };
    }
}

impl Drop for RunningJobGuard<'_> {
    fn drop(&mut self) {
        {
            let mut queue = self
                .shared
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            queue.finish_job(self.job_id, self.meta, self.outcome);
        }
        self.shared.1.notify_all();
    }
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
        let (out, replies) = mpsc::sync_channel::<Value>(PENDING_LIMIT + 4);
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
                let (job_id, job, overtaken) = {
                    let mut queue = shared.0.lock().unwrap();
                    loop {
                        if queue.disconnected {
                            return;
                        }
                        if let Some(taken) = queue.take() {
                            break taken;
                        }
                        queue = shared.1.wait(queue).unwrap();
                    }
                };
                // Even reset and resume recheck the original generation at commit.
                // Keep the reader free to interrupt a worker waiting on the kernel.
                // RAII guard ensures `running` and `AcquireSlot` are finalized even on panic,
                // BEFORE checking reply send errors and AFTER inner `ActiveWaitGuard` drops.
                let (reply, send_failed) = {
                    let mut guard = RunningJobGuard::new(shared, job_id, &job.meta);
                    let mut send_failed = false;
                    for cancelled in overtaken {
                        if out
                            .send(jsonrpc_error(
                                cancelled["id"].clone(),
                                -32001,
                                "Cancelled before dispatch / 送信前に中止しました",
                            ))
                            .is_err()
                        {
                            send_failed = true;
                        }
                    }

                    let resolved_owner_gen = match &job.meta.expects {
                        OwnerGenExpectation::Fixed(g) => Ok(OwnerGenCheck::Fixed(*g)),
                        OwnerGenExpectation::Unowned => Ok(OwnerGenCheck::Unowned),
                        OwnerGenExpectation::Unchecked => Ok(OwnerGenCheck::Unchecked),
                        OwnerGenExpectation::FromAcquire(slot) => {
                            match *slot.lock().unwrap_or_else(|e| e.into_inner()) {
                                AcquireSlotState::Acquired(g) => Ok(OwnerGenCheck::Fixed(g)),
                                AcquireSlotState::Failed | AcquireSlotState::Pending => Err(()),
                            }
                        }
                    };

                    let (reply, acquired_gen) = match resolved_owner_gen {
                        Ok(owner_gen)
                            if !job
                                .lane
                                .as_ref()
                                .is_some_and(|l| l.interrupted(runtime)) =>
                        {
                            let queued_ctx =
                                job.lane.as_ref().and_then(|l| l.generation).map(|gen| {
                                    QueuedContext {
                                        generation: gen,
                                        owner_gen,
                                    }
                                });
                            handle_queued_message_with_context(runtime, &job.request, queued_ctx)
                        }
                        _ => (
                            Some(jsonrpc_error(
                                job.request["id"].clone(),
                                -32001,
                                "Interrupted in queue. Not sent. / 待機中に中断したため送信しませんでした。",
                            )),
                            None,
                        ),
                    };

                    guard.set_acquired_gen(acquired_gen);
                    (reply, send_failed)
                };

                if let Some(value) = reply {
                    if out.send(value).is_err() {
                        return;
                    }
                }
                if send_failed {
                    return;
                }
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
                                .any(|key| job.request["params"]["arguments"][*key] == args["agent_id"])
                        {
                            finalize_acquire_slot(&mut queue, &job.meta, AcquireSlotState::Failed);
                            skipped.push(job.request);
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
                // Check duplicate/global `wait_until` limit atomically across pending + running + active_waits.
                if let Some((ref w_agent, w_wid)) = parse_wait_key(&msg) {
                    if queue.wait_limit_conflict(runtime, w_agent, w_wid) {
                        drop(queue);
                        send_control(&out, wait_limit_error_response(msg["id"].clone()))?;
                        continue;
                    }
                }
                if msg["method"] == "tools/call" {
                    for key in ["agent_id", "from_agent_id", "to_agent_id"] {
                        if let Some(id) = args[key].as_str() {
                            agents.insert(id.to_string());
                        }
                    }
                }
                let lane = Lane::enqueue(runtime, &msg);
                let meta = build_job_ownership_meta(&mut queue, runtime, &msg);
                queue
                    .pending
                    .push_back(QueuedJob::from_lane_and_request(lane, meta, msg));
                shared.1.notify_all();
            }
            Ok(())
        })();
        let busy = {
            let mut queue = shared.0.lock().unwrap();
            queue.disconnected = true;
            let drained: Vec<_> = queue.pending.drain(..).collect();
            for job in drained {
                finalize_acquire_slot(&mut queue, &job.meta, AcquireSlotState::Failed);
            }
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

    use crate::server::handle_queued_message;

    fn job(agent: &str, window: &str) -> QueuedJob {
        let msg = json!({"method":"tools/call", "params":{"name":"click",
            "arguments":{"agent_id":agent, "window_id":format!("win:{window}:2:3")}}});
        QueuedJob::from_lane_and_request(Lane::for_request(&msg), JobOwnershipMeta::default(), msg)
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
        let first = Lane::enqueue(&rt, &job("first", "1").request).unwrap();
        let other = Lane::enqueue(&rt, &job("other", "2").request).unwrap();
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
        queue.pending.push_back(QueuedJob::from_lane_and_request(
            None,
            JobOwnershipMeta::default(),
            Value::Null,
        ));
        queue.pending.push_back(job("d", "3"));
        assert_eq!(queue.take().unwrap().1.lane.unwrap().agent, "a");
        assert_eq!(queue.take().unwrap().1.lane.unwrap().agent, "c");
        assert!(queue.take().is_none());
        queue.running.clear();
        assert_eq!(queue.take().unwrap().1.lane.unwrap().agent, "b");
        assert!(queue.take().is_none());
        queue.running.clear();
        assert!(queue.take().unwrap().1.lane.is_none());
        assert!(queue.take().is_none());
        let mut stop =
            json!({"method":"tools/call", "params":{"name":"emergency_stop","arguments":{}}});
        assert!(is_stop(&stop));
        stop["params"]["arguments"]["reset"] = json!(true);
        assert!(!is_stop(&stop));
    }

    #[test]
    fn scheduler_allows_the_holder_to_release_the_waited_window() {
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
        for release in ["release_resource", "release_window", "unassign_window"] {
            let mut queue = Queue::default();
            for (agent, name) in [("pending", "acquire_resource"), ("holder", release)] {
                let msg = json!({"method":"tools/call", "params":{"name":name,
                    "arguments":{"agent_id":agent, "window_id":"win:1:2:3","resource_kind":"window"}}});
                let meta = build_job_ownership_meta(&mut queue, &rt, &msg);
                queue
                    .pending
                    .push_back(QueuedJob::from_lane_and_request(Lane::for_request(&msg), meta, msg));
                if agent == "pending" {
                    let click_msg = json!({"method":"tools/call", "params":{"name":"click",
                        "arguments":{"agent_id":"pending", "window_id":"win:1:2:3"}}});
                    let click_meta = build_job_ownership_meta(&mut queue, &rt, &click_msg);
                    queue.pending.push_back(QueuedJob::from_lane_and_request(
                        Lane::for_request(&click_msg),
                        click_meta,
                        click_msg,
                    ));
                }
            }
            let (acq_id, acq_job, _) = queue.take().unwrap();
            assert!(acq_job.lane.as_ref().unwrap().waiting);
            let (rel_id, rel_job, _) = queue.take().unwrap();
            assert_eq!(rel_job.lane.as_ref().unwrap().agent, "holder");
            // While `acquire_resource` slot is still Pending, dependent `click` cannot be taken.
            assert!(queue.take().is_none());
            // Finalize holder release first; dependent `click` is STILL Pending until acquire finishes.
            queue.running.retain(|(id, _, _)| *id != rel_id);
            assert!(queue.take().is_none());
            // Finalize acquire slot with Acquired(1) -> remove from running -> dependent click unlocks.
            finalize_acquire_slot(&mut queue, &acq_job.meta, AcquireSlotState::Acquired(1));
            queue.running.retain(|(id, _, _)| *id != acq_id);
            let (_, click_job, _) = queue.take().unwrap();
            assert_eq!(click_job.lane.unwrap().agent, "pending");
        }
    }

    #[test]
    fn running_job_removal_uses_unique_job_id_not_lane_equality() {
        let mut queue = Queue::default();
        let w_msg = json!({"id":1,"method":"tools/call","params":{"name":"wait_until",
            "arguments":{"agent_id":"a","window_id":"win:1:2:3","condition":{"kind":"text_appears","text":"ok"}}}});
        queue.pending.push_back(QueuedJob::from_lane_and_request(
            Lane::for_request(&w_msg),
            JobOwnershipMeta::default(),
            w_msg.clone(),
        ));
        queue.pending.push_back(QueuedJob::from_lane_and_request(
            Lane::for_request(&w_msg),
            JobOwnershipMeta::default(),
            w_msg,
        ));
        let (id1, _job1, _) = queue.take().unwrap();
        let (id2, job2, _) = queue.take().unwrap();
        assert_ne!(id1, id2);
        assert_eq!(queue.running.len(), 2);
        // Exercise the production removal helper directly.
        queue.finish_job(id2, &job2.meta, AcquireSlotState::Failed);
        assert_eq!(queue.running.len(), 1);
        assert_eq!(queue.running[0].0, id1);
    }

    #[test]
    fn running_job_guard_cleans_up_running_and_acquire_slot_on_panic() {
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
        let shared = (Mutex::new(Queue::default()), Condvar::new());
        let acq_msg = json!({"id":1,"method":"tools/call","params":{"name":"assign_window",
            "arguments":{"agent_id":"a","window_id":"win:1:2:3"}}});
        let click_msg = json!({"id":2,"method":"tools/call","params":{"name":"click",
            "arguments":{"agent_id":"a","window_id":"win:1:2:3","x":1,"y":1}}});

        let (acq_id, acq_job) = {
            let mut queue = shared.0.lock().unwrap();
            let acq_meta = build_job_ownership_meta(&mut queue, &rt, &acq_msg);
            queue.pending.push_back(QueuedJob::from_lane_and_request(
                Lane::for_request(&acq_msg),
                acq_meta,
                acq_msg,
            ));
            let click_meta = build_job_ownership_meta(&mut queue, &rt, &click_msg);
            queue.pending.push_back(QueuedJob::from_lane_and_request(
                Lane::for_request(&click_msg),
                click_meta,
                click_msg,
            ));
            let (id, job, _) = queue.take().unwrap();
            // Dependent click cannot be taken while assign_window slot is Pending.
            assert!(queue.take().is_none());
            (id, job)
        };

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = RunningJobGuard::new(&shared, acq_id, &acq_job.meta);
            panic!("simulated worker panic");
        }));
        assert!(panicked.is_err());

        let mut queue = shared.0.lock().unwrap();
        assert!(
            queue.running.is_empty(),
            "RAII guard must remove panicked job_id from running"
        );
        assert!(
            queue.latest_acquire.is_empty(),
            "RAII guard must clear latest_acquire entry on panic"
        );
        let (_, _, ref slot) = acq_job.meta.publishes.as_ref().unwrap();
        assert_eq!(*slot.lock().unwrap(), AcquireSlotState::Failed);
        // Dependent click is now unblocked to run (and fail its FromAcquire check cleanly).
        let (_click_id, click_job, _) = queue.take().expect("dependent job must not wedge");
        assert!(matches!(
            click_job.meta.expects,
            OwnerGenExpectation::FromAcquire(ref s) if *s.lock().unwrap() == AcquireSlotState::Failed
        ));
    }

    #[test]
    fn wait_until_release_overtakes_pending_click_and_read_only_barrier_and_cancels_stale_click() {
        use crunch_mouse_core::{
            AdapterInfo, AllowedOp, AppAdapter, BackendKind, CaptureResult, CaptureStatus,
            CaptureTarget, CoreError, ExecutionOutcome, FieldProtection, InputAction, RectI32,
            SideEffectReport, UiElementNode, UiTreeSnapshot, VerificationStatus, WindowInfo,
            WindowLiveness,
        };
        use crunch_mouse_runtime::{CaptureOptions, PlatformCapabilities};

        struct WaitStubBackend {
            inner: StubPlatformBackend,
        }
        impl PlatformBackend for WaitStubBackend {
            fn platform_name(&self) -> &'static str {
                "wait-fixture"
            }
            fn platform_capabilities(&self) -> PlatformCapabilities {
                self.inner.platform_capabilities()
            }
            fn list_windows(
                &self,
                i: bool,
                e: &HashSet<u64>,
                o: &dyn Fn(WindowId) -> Option<String>,
            ) -> Vec<WindowInfo> {
                self.inner.list_windows(i, e, o)
            }
            fn resolve_window(
                &self,
                w: WindowId,
                o: &dyn Fn(WindowId) -> Option<String>,
            ) -> Option<WindowInfo> {
                self.inner.resolve_window(w, o)
            }
            fn window_liveness(&self, w: WindowId) -> WindowLiveness {
                self.inner.window_liveness(w)
            }
            fn get_ui_tree(
                &self,
                w: &WindowInfo,
                _: usize,
                _: usize,
            ) -> Result<UiTreeSnapshot, CoreError> {
                Ok(UiTreeSnapshot {
                    window_id: w.window_id,
                    captured_at_ms: 1,
                    untrusted_external_data: true,
                    element_count: 1,
                    complete: true,
                    root: UiElementNode {
                        element_id: "r".into(),
                        name: "Idle".into(),
                        control_type: "Window".into(),
                        automation_id: String::new(),
                        class_name: "fake".into(),
                        bounding_rect: w.client_rect,
                        enabled: true,
                        offscreen: false,
                        value: None,
                        toggle_state: None,
                        supported_patterns: vec![],
                        parent_id: None,
                        children: vec![],
                        protection: FieldProtection::Public,
                    },
                })
            }
            fn capture(
                &self,
                w: Option<&WindowInfo>,
                t: &CaptureTarget,
                o: &CaptureOptions,
            ) -> CaptureResult {
                let _ = (w, t, o);
                CaptureResult::failed(CaptureStatus::Unavailable {
                    reason: "fixture".into(),
                })
            }
        }

        struct ClickCounter(Arc<std::sync::atomic::AtomicUsize>);
        impl AppAdapter for ClickCounter {
            fn info(&self) -> AdapterInfo {
                AdapterInfo {
                    adapter_id: "cnt".into(),
                    name: "cnt".into(),
                    endpoint: None,
                    matched_apps: vec!["fixture".into()],
                    non_interfering: true,
                    supported_ops: vec![AllowedOp::Click],
                    semantic_actions: vec![],
                }
            }
            fn execute(&self, _: &WindowInfo, _: &InputAction) -> Result<ExecutionOutcome, CoreError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ExecutionOutcome {
                    backend: BackendKind::AppAdapter,
                    dispatched: true,
                    verification: VerificationStatus::Verified {
                        evidence: "ok".into(),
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

        let clicks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stub = StubPlatformBackend::new("fixture");
        let wid = WindowId::new(10, 2, 3);
        stub.register_window(WindowInfo {
            window_id: wid,
            canonical_id: wid.canonical(),
            hwnd: 10,
            pid: 2,
            process_start_time_100ns: 3,
            app_name: "fixture".into(),
            class_name: "fake".into(),
            title: "T".into(),
            visible: true,
            minimized: false,
            window_rect: RectI32::new(0, 0, 80, 60),
            client_rect: RectI32::new(0, 0, 80, 60),
            owner_agent: None,
            available_backends: vec![BackendKind::AppAdapter],
            dpi: 96,
            is_elevated: Some(false),
        });
        let rt = MouseRuntime::with_backend(
            WaitStubBackend { inner: stub },
            RuntimeConfig {
                enable_hotkey: false,
                enable_overlay: false,
                enable_human_monitor: false,
                disable_lean_kernel: true,
                ..Default::default()
            },
        );
        rt.register_adapter(Arc::new(ClickCounter(Arc::clone(&clicks))));
        let (cursor, _) = rt
            .assign_window("a", wid, None, None, None, None, true)
            .unwrap();
        let cid = cursor.cursor_id;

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
            let send = |id: u64, name: &str, args: Value| {
                let msg = json!({"id":id,"jsonrpc":"2.0","method":"tools/call",
                    "params":{"name":name,"arguments":args}});
                input.send(format!("{msg}\n")).unwrap();
            };

            // Start long wait_until on W.
            send(
                1,
                "wait_until",
                json!({"agent_id":"a","window_id":wid.canonical(),
                    "condition":{"kind":"text_appears","text":"Never"},
                    "timeout_ms":5000,"poll_interval_ms":2000}),
            );
            let spin = std::time::Instant::now() + Duration::from_secs(2);
            while !rt.has_active_wait("a", wid) && std::time::Instant::now() < spin {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(rt.has_active_wait("a", wid));

            // Queue pending click, duplicate wait_until (must immediately fail wait_limit_exceeded),
            // read-only get_state barrier, then release_window + re-acquire_window.
            send(
                2,
                "click",
                json!({"agent_id":"a","cursor_id":cid,"window_id":wid.canonical(),"x":5,"y":5}),
            );
            send(
                3,
                "wait_until",
                json!({"agent_id":"a","window_id":wid.canonical(),
                    "condition":{"kind":"text_appears","text":"Dup"},
                    "timeout_ms":1000,"poll_interval_ms":100}),
            );
            // Duplicate wait_until must be rejected immediately without waiting behind click.
            let dup_reply = replies.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(dup_reply["id"], 3);
            assert_eq!(dup_reply["result"]["isError"], true);
            assert!(dup_reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("wait_limit_exceeded"));

            send(4, "get_state", json!({}));
            send(
                5,
                "release_window",
                json!({"agent_id":"a","window_id":wid.canonical()}),
            );
            send(
                6,
                "acquire_window",
                json!({"agent_id":"a","cursor_id":cid,"window_id":wid.canonical()}),
            );

            let mut map = HashMap::new();
            for _ in 0..5 {
                let r = replies.recv_timeout(Duration::from_secs(2)).unwrap();
                map.insert(r["id"].as_u64().unwrap(), r);
            }
            // Wait #1 must terminate with ownership_lost (fast, not 5s timeout).
            let w1_text = map[&1]["result"]["content"][0]["text"].as_str().unwrap();
            assert!(w1_text.contains("\"ownership_lost\""), "got: {w1_text}");
            // Pending click #2 must be cancelled with -32001 and NEVER executed even after re-acquire #6.
            assert_eq!(map[&2]["error"]["code"], -32001);
            assert_eq!(clicks.load(std::sync::atomic::Ordering::SeqCst), 0);
            // Read-only get_state #4, release #5, and re-acquire #6 all succeed.
            assert_ne!(map[&4]["result"]["isError"], true);
            assert_ne!(map[&5]["result"]["isError"], true);
            assert_ne!(map[&6]["result"]["isError"], true);

            drop(input);
            server.join().unwrap().unwrap();
        });
    }

    #[test]
    fn unowned_acquire_slot_handoff_and_batch_sleep_enforce_ownership_generation() {
        use crunch_mouse_core::{
            AdapterInfo, AllowedOp, AppAdapter, BackendKind, CoreError, ExecutionOutcome,
            InputAction, SideEffectReport, VerificationStatus, WindowInfo,
        };

        struct Counter(Arc<std::sync::atomic::AtomicUsize>);
        impl AppAdapter for Counter {
            fn info(&self) -> AdapterInfo {
                AdapterInfo {
                    adapter_id: "c".into(),
                    name: "c".into(),
                    endpoint: None,
                    matched_apps: vec!["fixture".into()],
                    non_interfering: true,
                    supported_ops: vec![AllowedOp::Click],
                    semantic_actions: vec![],
                }
            }
            fn execute(&self, _: &WindowInfo, _: &InputAction) -> Result<ExecutionOutcome, CoreError> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ExecutionOutcome {
                    backend: BackendKind::AppAdapter,
                    dispatched: true,
                    verification: VerificationStatus::Verified {
                        evidence: "ok".into(),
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

        let clicks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rt = Arc::new(MouseRuntime::with_backend(
            StubPlatformBackend::new("fixture"),
            RuntimeConfig {
                enable_hotkey: false,
                enable_overlay: false,
                enable_human_monitor: false,
                disable_lean_kernel: true,
                ..Default::default()
            },
        ));
        rt.register_adapter(Arc::new(Counter(Arc::clone(&clicks))));
        let wid = register_window(&rt, 77, "Title");
        let cid_a = rt.create_cursor("a", None, None, None).unwrap().cursor_id;
        let cid_b = rt.create_cursor("b", None, None, None).unwrap().cursor_id;

        // 1. Unowned operation queued without prior acquire is rejected even if acquired out-of-band.
        let unowned_ctx = QueuedContext {
            generation: rt.interruption_generation("a"),
            owner_gen: OwnerGenCheck::Unowned,
        };
        rt.acquire_window("a", wid, Some(&cid_a)).unwrap();
        let (unowned_res, _) = crate::tools::call_queued_tool_with_context(
            &rt,
            "click",
            &json!({"agent_id":"a","cursor_id":cid_a,"window_id":wid.canonical(),"x":1,"y":1}),
            Some(unowned_ctx),
        );
        assert_eq!(unowned_res["isError"], true);
        assert!(unowned_res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("window_not_owned"));
        assert_eq!(clicks.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 2. Queued acquire_window -> click fails if out-of-band release+reacquire happens in between.
        rt.release_window("a", wid).unwrap();
        let (acq_res, acq_gen) = crate::tools::call_queued_tool_with_context(
            &rt,
            "acquire_window",
            &json!({"agent_id":"a","cursor_id":cid_a,"window_id":wid.canonical()}),
            None,
        );
        assert_ne!(acq_res["isError"], true);
        let gen_from_acq = acq_gen.expect("acquire_window must return ownership_generation");
        // Simulate HTTP release + re-acquire bumping ownership_generation.
        rt.release_window("a", wid).unwrap();
        rt.acquire_window("a", wid, Some(&cid_a)).unwrap();
        let stale_ctx = QueuedContext {
            generation: rt.interruption_generation("a"),
            owner_gen: OwnerGenCheck::Fixed(gen_from_acq),
        };
        let (stale_click, _) = crate::tools::call_queued_tool_with_context(
            &rt,
            "click",
            &json!({"agent_id":"a","cursor_id":cid_a,"window_id":wid.canonical(),"x":1,"y":1}),
            Some(stale_ctx),
        );
        assert_eq!(stale_click["isError"], true);
        assert_eq!(clicks.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 3. assign_window & handoff_window publish ownership_generation via JobOwnershipMeta.
        rt.release_window("a", wid).unwrap();
        let (assign_res, assign_gen) = crate::tools::call_queued_tool_with_context(
            &rt,
            "assign_window",
            &json!({"agent_id":"a","window_id":wid.canonical()}),
            None,
        );
        assert_ne!(assign_res["isError"], true);
        let assign_gen = assign_gen.expect("assign_window must return ownership_generation");
        let (handoff_res, handoff_gen) = crate::tools::call_queued_tool_with_context(
            &rt,
            "handoff_window",
            &json!({"from_agent_id":"a","to_agent_id":"b","window_id":wid.canonical()}),
            None,
        );
        assert_ne!(handoff_res["isError"], true);
        let handoff_gen = handoff_gen.expect("handoff_window must return ownership_generation");
        assert!(handoff_gen > assign_gen);

        // 4. batch_actions Sleep is interrupted immediately if ownership is released + re-acquired mid-sleep.
        let rt_bg = Arc::clone(&rt);
        let cid_b_bg = cid_b.clone();
        let batch_handle = thread::spawn(move || {
            crate::tools::call_queued_tool_with_context(
                &rt_bg,
                "batch_actions",
                &json!({
                    "agent_id":"b",
                    "cursor_id":cid_b_bg,
                    "window_id":wid.canonical(),
                    "actions":[
                        {"op":"sleep","duration_ms":1500},
                        {"op":"click","x":2,"y":2}
                    ]
                }),
                Some(QueuedContext {
                    generation: rt_bg.interruption_generation("b"),
                    owner_gen: OwnerGenCheck::Fixed(handoff_gen),
                }),
            )
            .0
        });
        thread::sleep(Duration::from_millis(60));
        rt.release_window("b", wid).unwrap();
        rt.acquire_window("b", wid, Some(&cid_b)).unwrap();
        let batch_res = batch_handle.join().unwrap();
        assert_eq!(batch_res["isError"], true);
        assert_eq!(clicks.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 5. Failed acquire_window cancels dependent click in stdio queue with -32001.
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
            // Window is currently owned by `b`; `a`'s acquire_window fails -> `a`'s click must get -32001.
            let m1 = json!({"id":1,"jsonrpc":"2.0","method":"tools/call",
                "params":{"name":"acquire_window","arguments":{"agent_id":"a","cursor_id":cid_a,"window_id":wid.canonical()}}});
            let m2 = json!({"id":2,"jsonrpc":"2.0","method":"tools/call",
                "params":{"name":"click","arguments":{"agent_id":"a","cursor_id":cid_a,"window_id":wid.canonical(),"x":3,"y":3}}});
            input.send(format!("{m1}\n")).unwrap();
            input.send(format!("{m2}\n")).unwrap();
            let r1 = replies.recv_timeout(Duration::from_secs(2)).unwrap();
            let r2 = replies.recv_timeout(Duration::from_secs(2)).unwrap();
            let by_id: HashMap<u64, Value> = [r1, r2]
                .into_iter()
                .map(|r| (r["id"].as_u64().unwrap(), r))
                .collect();
            assert_eq!(by_id[&1]["result"]["isError"], true);
            assert_eq!(by_id[&2]["error"]["code"], -32001);
            assert_eq!(clicks.load(std::sync::atomic::Ordering::SeqCst), 0);
            drop(input);
            server.join().unwrap().unwrap();
        });
    }
}
