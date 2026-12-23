//! Conditional read-only UI text wait (`wait_until`, S1).
//!
//! Never injects input, never steals focus, and never echoes condition text or UI text
//! into responses, errors, or audit logs.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crunch_mouse_core::{CoreError, FieldProtection, UiElementNode, UiTreeSnapshot, WindowId};
use serde::{Deserialize, Serialize};

pub const WAIT_DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const WAIT_MAX_TIMEOUT_MS: u64 = 30_000;
pub const WAIT_DEFAULT_POLL_INTERVAL_MS: u64 = 250;
pub const WAIT_MIN_POLL_INTERVAL_MS: u64 = 100;
pub const WAIT_MAX_POLL_INTERVAL_MS: u64 = 2_000;
pub const WAIT_DEFAULT_MAX_DEPTH: usize = 8;
pub const WAIT_MAX_DEPTH: usize = 24;
pub const WAIT_DEFAULT_MAX_NODES: usize = 512;
pub const WAIT_MAX_NODES: usize = 1_500;
pub const WAIT_SINGLE_POLL_CAP_MS: u64 = 1_500;
pub const WAIT_MAX_TEXT_CHARS: usize = 256;
pub const WAIT_MAX_TEXT_BYTES: usize = 1_024;
pub const MAX_CONCURRENT_WAITS: usize = 2;

/// Computes the single-poll absolute deadline, strictly bounded by both `WAIT_SINGLE_POLL_CAP_MS`
/// and the overall `deadline` (never inflating a sub-100ms remaining budget).
/// Returns `None` when `timeout_ms > 0` and `now >= deadline`.
pub(crate) fn compute_poll_deadline(
    now: Instant,
    deadline: Instant,
    timeout_ms: u64,
) -> Option<Instant> {
    let cap = Duration::from_millis(WAIT_SINGLE_POLL_CAP_MS);
    if timeout_ms == 0 {
        Some(now + cap)
    } else {
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            None
        } else {
            Some(now + remaining.min(cap))
        }
    }
}

/// Ownership-generation expectation propagated from a transport queue into runtime authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OwnerGenCheck {
    /// Window was owned (or acquired by a preceding queued request) at this exact generation.
    Fixed(u64),
    /// Window was unowned with no preceding acquire request; must reject even if acquired later.
    Unowned,
    /// Direct internal/Rust API call without transport-queue ownership binding.
    #[default]
    Unchecked,
}

/// Server-assigned admission context for queued transport requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedContext {
    pub generation: (u64, u64),
    pub owner_gen: OwnerGenCheck,
}

impl QueuedContext {
    pub fn unchecked(generation: (u64, u64)) -> Self {
        Self {
            generation,
            owner_gen: OwnerGenCheck::Unchecked,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMatchMode {
    #[default]
    Contains,
    Exact,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WaitCondition {
    TextAppears {
        text: String,
        #[serde(default)]
        match_mode: WaitMatchMode,
        #[serde(default)]
        case_sensitive: bool,
    },
    TextDisappears {
        text: String,
        #[serde(default)]
        match_mode: WaitMatchMode,
        #[serde(default)]
        case_sensitive: bool,
    },
}

impl WaitCondition {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::TextAppears { .. } => "text_appears",
            Self::TextDisappears { .. } => "text_disappears",
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        let text = match self {
            Self::TextAppears { text, .. } | Self::TextDisappears { text, .. } => text,
        };
        let trimmed = text.trim();
        if trimmed.is_empty()
            || text.chars().count() > WAIT_MAX_TEXT_CHARS
            || text.len() > WAIT_MAX_TEXT_BYTES
            || trimmed == "[REDACTED]"
        {
            return Err(CoreError::InvalidCoordinate {
                reason: "Invalid wait condition text. / 待機条件の文字列が無効です。".into(),
            });
        }
        Ok(())
    }

    /// Evaluates the condition against `tree`.
    ///
    /// - `TextAppears`: returns `true` when at least one `FieldProtection::Public` node matches.
    /// - `TextDisappears`: returns `true` ONLY when `tree.complete == true` and 0 public nodes match.
    pub fn evaluate(&self, tree: &UiTreeSnapshot) -> bool {
        match self {
            Self::TextAppears {
                text,
                match_mode,
                case_sensitive,
            } => tree_contains_text(&tree.root, text, *match_mode, *case_sensitive),
            Self::TextDisappears {
                text,
                match_mode,
                case_sensitive,
            } => {
                tree.complete
                    && !tree_contains_text(&tree.root, text, *match_mode, *case_sensitive)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOptions {
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
    pub max_depth: usize,
    pub max_nodes: usize,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            timeout_ms: WAIT_DEFAULT_TIMEOUT_MS,
            poll_interval_ms: WAIT_DEFAULT_POLL_INTERVAL_MS,
            max_depth: WAIT_DEFAULT_MAX_DEPTH,
            max_nodes: WAIT_DEFAULT_MAX_NODES,
        }
    }
}

impl WaitOptions {
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.timeout_ms > WAIT_MAX_TIMEOUT_MS
            || !(WAIT_MIN_POLL_INTERVAL_MS..=WAIT_MAX_POLL_INTERVAL_MS)
                .contains(&self.poll_interval_ms)
            || !(1..=WAIT_MAX_DEPTH).contains(&self.max_depth)
            || !(1..=WAIT_MAX_NODES).contains(&self.max_nodes)
        {
            return Err(CoreError::InvalidCoordinate {
                reason: "Invalid wait options. / 待機オプションが無効です。".into(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitStatus {
    Met,
    Timeout,
    Paused,
    EmergencyStopped,
    OwnershipLost,
    WindowClosed,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitTimeoutReason {
    ConditionNotMet,
    IncompleteTree,
    ReadError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitPauseReason {
    Paused,
    PausedByHuman,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOutcome {
    pub untrusted_external_data: bool,
    pub status: WaitStatus,
    pub stop_required: bool,
    pub error_code: Option<String>,
    pub timeout_reason: Option<WaitTimeoutReason>,
    pub pause_reason: Option<WaitPauseReason>,
    pub window_id: String,
    pub condition_kind: String,
    pub elapsed_ms: u64,
    pub polls: u64,
    pub incomplete_polls: u64,
    pub last_error: Option<String>,
}

/// Checks whether any `FieldProtection::Public` node in `root` matches `needle`.
///
/// Nodes with `Protected` or `Unknown` protection are completely skipped.
/// Any field containing `"[REDACTED]"` is also excluded from matching.
pub fn tree_contains_text(
    root: &UiElementNode,
    needle: &str,
    match_mode: WaitMatchMode,
    case_sensitive: bool,
) -> bool {
    let prepared_needle = prepare_str(needle, match_mode, case_sensitive);
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.protection == FieldProtection::Public {
            if field_matches(&node.name, &prepared_needle, match_mode, case_sensitive) {
                return true;
            }
            if let Some(ref val) = node.value {
                if field_matches(val, &prepared_needle, match_mode, case_sensitive) {
                    return true;
                }
            }
        }
        for child in node.children.iter().rev() {
            stack.push(child);
        }
    }
    false
}

fn prepare_str(s: &str, match_mode: WaitMatchMode, case_sensitive: bool) -> String {
    let base = match match_mode {
        WaitMatchMode::Contains => s,
        WaitMatchMode::Exact => s.trim(),
    };
    if case_sensitive {
        base.to_string()
    } else {
        base.to_lowercase()
    }
}

fn field_matches(
    candidate: &str,
    prepared_needle: &str,
    match_mode: WaitMatchMode,
    case_sensitive: bool,
) -> bool {
    if candidate.is_empty() || candidate.contains("[REDACTED]") {
        return false;
    }
    let prepared_cand = prepare_str(candidate, match_mode, case_sensitive);
    match match_mode {
        WaitMatchMode::Contains => prepared_cand.contains(prepared_needle),
        WaitMatchMode::Exact => prepared_cand == prepared_needle,
    }
}

pub(crate) fn validate_agent_cursor(agent_id: &str, cursor_id: Option<&str>) -> Result<(), CoreError> {
    if agent_id.trim().is_empty() || cursor_id.is_some_and(|c| c.trim().is_empty()) {
        return Err(CoreError::InvalidCoordinate {
            reason: "agent_id and optional cursor_id must be non-empty. / agent_id および cursor_id は空にできません。".into(),
        });
    }
    Ok(())
}

/// Concurrency limiter for active `wait_until` operations.
///
/// Lock order contract: `queue (shared.0) -> active_waits`. Never acquire `queue` while holding this mutex.
#[derive(Default)]
pub(crate) struct ActiveWaits {
    active: Mutex<HashSet<(String, WindowId)>>,
}

pub(crate) struct ActiveWaitGuard<'a> {
    owner: &'a ActiveWaits,
    key: (String, WindowId),
}

impl Drop for ActiveWaitGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut set) = self.owner.active.lock() {
            set.remove(&self.key);
        }
    }
}

impl ActiveWaits {
    pub(crate) fn try_reserve(
        &self,
        agent_id: &str,
        window_id: WindowId,
    ) -> Result<ActiveWaitGuard<'_>, CoreError> {
        let mut set = self.active.lock().unwrap();
        let key = (agent_id.to_string(), window_id);
        if set.contains(&key) || set.len() >= MAX_CONCURRENT_WAITS {
            return Err(CoreError::PermissionDenied {
                agent_id: agent_id.to_string(),
                operation: "wait_limit_exceeded".into(),
                reason: "Concurrent wait_until limit reached. / wait_until の同時実行上限に達しました。"
                    .into(),
            });
        }
        set.insert(key.clone());
        Ok(ActiveWaitGuard { owner: self, key })
    }

    pub(crate) fn contains(&self, agent_id: &str, window_id: WindowId) -> bool {
        self.active
            .lock()
            .unwrap()
            .contains(&(agent_id.to_string(), window_id))
    }

    pub(crate) fn keys(&self) -> Vec<(String, WindowId)> {
        self.active.lock().unwrap().iter().cloned().collect()
    }
}


#[cfg(test)]
mod tests {
    use std::collections::{HashSet, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use crunch_mouse_core::{
        BackendKind, CaptureResult, CaptureStatus, CaptureTarget, CoreError, EngineState,
        FieldProtection, HumanActivitySample, LockMode, LockWaitPolicy, OperationMode, PointI32,
        RectI32, ResourceKind, UiElementNode, UiTreeSnapshot, WindowId, WindowInfo, WindowLiveness,
    };

    use super::*;
    use crate::{
        CaptureOptions, MouseRuntime, PlatformBackend, PlatformCapabilities, RuntimeConfig,
        StubPlatformBackend,
    };

    fn make_node(
        id: &str,
        name: &str,
        value: Option<&str>,
        protection: FieldProtection,
        children: Vec<UiElementNode>,
    ) -> UiElementNode {
        UiElementNode {
            element_id: id.into(),
            name: name.into(),
            control_type: "Text".into(),
            automation_id: "auto_id_secret".into(),
            class_name: "Static".into(),
            bounding_rect: RectI32::new(0, 0, 100, 20),
            enabled: true,
            offscreen: false,
            value: value.map(str::to_string),
            toggle_state: None,
            supported_patterns: vec![],
            parent_id: None,
            children,
            protection,
        }
    }

    fn make_tree(wid: WindowId, complete: bool, root: UiElementNode) -> UiTreeSnapshot {
        UiTreeSnapshot {
            window_id: wid,
            captured_at_ms: 1,
            untrusted_external_data: true,
            element_count: 1 + root.children.len(),
            root,
            complete,
        }
    }

    fn make_window(hwnd: u64, title: &str) -> WindowInfo {
        let wid = WindowId::new(hwnd, 100, 200);
        WindowInfo {
            window_id: wid,
            canonical_id: wid.canonical(),
            hwnd,
            pid: wid.pid,
            process_start_time_100ns: wid.process_start_time_100ns,
            app_name: "demo.exe".into(),
            title: title.into(),
            class_name: "DemoWnd".into(),
            window_rect: RectI32::new(0, 0, 400, 300),
            client_rect: RectI32::new(0, 0, 400, 300),
            dpi: 96,
            visible: true,
            minimized: false,
            owner_agent: None,
            available_backends: vec![BackendKind::UiAutomation],
            is_elevated: Some(false),
        }
    }

    type PollFn = Box<dyn FnMut(Instant) -> Result<UiTreeSnapshot, CoreError> + Send>;

    struct MockWaitBackend {
        windows: Mutex<Vec<WindowInfo>>,
        liveness: Mutex<WindowLiveness>,
        polls: Mutex<VecDeque<PollFn>>,
        default_tree: Mutex<Option<Result<UiTreeSnapshot, CoreError>>>,
        observed_deadlines: Mutex<Vec<Duration>>,
        resolved_deadlines: Mutex<Vec<Duration>>,
        liveness_deadlines: Mutex<Vec<Duration>>,
        read_count: AtomicUsize,
    }

    impl MockWaitBackend {
        fn new(win: WindowInfo) -> Self {
            Self {
                windows: Mutex::new(vec![win]),
                liveness: Mutex::new(WindowLiveness::Alive),
                polls: Mutex::new(VecDeque::new()),
                default_tree: Mutex::new(None),
                observed_deadlines: Mutex::new(Vec::new()),
                resolved_deadlines: Mutex::new(Vec::new()),
                liveness_deadlines: Mutex::new(Vec::new()),
                read_count: AtomicUsize::new(0),
            }
        }

        fn push_poll<F>(&self, f: F)
        where
            F: FnMut(Instant) -> Result<UiTreeSnapshot, CoreError> + Send + 'static,
        {
            self.polls.lock().unwrap().push_back(Box::new(f));
        }
    }

    impl PlatformBackend for MockWaitBackend {
        fn platform_name(&self) -> &'static str {
            "mock"
        }

        fn platform_capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                platform_name: "mock".into(),
                supports_native_strict_isolated: true,
                supports_virtual_display_isolation: false,
                supports_overlay: false,
                supports_global_hotkey: false,
                supports_human_monitor: false,
                notes: vec![],
            }
        }

        fn list_windows(
            &self,
            _: bool,
            _: &HashSet<u64>,
            owner_lookup: &dyn Fn(WindowId) -> Option<String>,
        ) -> Vec<WindowInfo> {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .map(|mut w| {
                    w.owner_agent = owner_lookup(w.window_id);
                    w
                })
                .collect()
        }

        fn resolve_window(
            &self,
            window_id: WindowId,
            owner_lookup: &dyn Fn(WindowId) -> Option<String>,
        ) -> Option<WindowInfo> {
            self.windows
                .lock()
                .unwrap()
                .iter()
                .find(|w| w.window_id == window_id)
                .cloned()
                .map(|mut w| {
                    w.owner_agent = owner_lookup(w.window_id);
                    w
                })
        }

        fn resolve_window_with_deadline(
            &self,
            window_id: WindowId,
            owner_lookup: &dyn Fn(WindowId) -> Option<String>,
            deadline: Instant,
        ) -> Option<WindowInfo> {
            self.resolved_deadlines
                .lock()
                .unwrap()
                .push(deadline.saturating_duration_since(Instant::now()));
            self.resolve_window(window_id, owner_lookup)
        }

        fn window_liveness(&self, _window_id: WindowId) -> WindowLiveness {
            *self.liveness.lock().unwrap()
        }

        fn window_liveness_with_deadline(
            &self,
            window_id: WindowId,
            deadline: Instant,
        ) -> WindowLiveness {
            self.liveness_deadlines
                .lock()
                .unwrap()
                .push(deadline.saturating_duration_since(Instant::now()));
            self.window_liveness(window_id)
        }

        fn get_ui_tree(
            &self,
            window: &WindowInfo,
            max_depth: usize,
            max_nodes: usize,
        ) -> Result<UiTreeSnapshot, CoreError> {
            self.get_ui_tree_with_deadline(
                window,
                max_depth,
                max_nodes,
                Instant::now() + Duration::from_secs(1),
            )
        }

        fn get_ui_tree_with_deadline(
            &self,
            _window: &WindowInfo,
            _max_depth: usize,
            _max_nodes: usize,
            deadline: Instant,
        ) -> Result<UiTreeSnapshot, CoreError> {
            self.read_count.fetch_add(1, Ordering::SeqCst);
            self.observed_deadlines
                .lock()
                .unwrap()
                .push(deadline.saturating_duration_since(Instant::now()));
            let next = self.polls.lock().unwrap().pop_front();
            if let Some(mut f) = next {
                return f(deadline);
            }
            if let Some(ref def) = *self.default_tree.lock().unwrap() {
                return def.clone();
            }
            Err(CoreError::BackendExecutionFailed {
                backend: "mock".into(),
                message: "no fixture".into(),
            })
        }

        fn capture(&self, _: Option<&WindowInfo>, _: &CaptureTarget, _: &CaptureOptions) -> CaptureResult {
            CaptureResult::failed(CaptureStatus::Unavailable {
                reason: "mock".into(),
            })
        }
    }

    fn test_runtime<B: PlatformBackend>(backend: B) -> MouseRuntime<B> {
        MouseRuntime::with_backend(
            backend,
            RuntimeConfig {
                enable_overlay: false,
                enable_hotkey: false,
                enable_human_monitor: false,
                disable_lean_kernel: true,
                ..Default::default()
            },
        )
    }

    #[test]
    fn ownership_generation_updates_across_all_seven_mutation_sites_without_double_increment() {
        let mut st = EngineState::new(OperationMode::StrictIsolated);
        let win = make_window(11, "App");
        let wid = win.window_id;
        st.create_cursor("a", None, None, None).unwrap();
        st.create_cursor("b", None, None, None).unwrap();
        assert_eq!(st.owner_and_generation(wid), (None, 0));

        // 1. acquire_resource(Window, ExclusiveWrite)
        st.acquire_resource("a", ResourceKind::Window { window_id: wid }, LockMode::ExclusiveWrite)
            .unwrap();
        assert_eq!(st.owner_and_generation(wid), (Some("a"), 1));
        // Re-acquiring by same owner does not bump generation.
        st.acquire_window("a", &win, None).unwrap();
        assert_eq!(st.owner_and_generation(wid), (Some("a"), 1));

        // 2. release_resource(Window)
        assert!(st.release_resource("a", &ResourceKind::Window { window_id: wid }));
        assert_eq!(st.owner_and_generation(wid), (None, 2));

        // 3. acquire_window_opts (via assign_window delegator: must increment ONCE, not twice)
        st.assign_window("a", &win, None, None, None, None, true).unwrap();
        assert_eq!(st.owner_and_generation(wid), (Some("a"), 3));

        // 4. handoff_window
        st.handoff_window("a", "b", &win, None, None, None, None).unwrap();
        assert_eq!(st.owner_and_generation(wid), (Some("b"), 4));

        // 5. release_window (via unassign_window delegator: must increment ONCE)
        st.unassign_window("b", wid).unwrap();
        assert_eq!(st.owner_and_generation(wid), (None, 5));

        // 6. cleanup_agent
        st.acquire_window("a", &win, None).unwrap();
        assert_eq!(st.owner_and_generation(wid), (Some("a"), 6));
        st.cleanup_agent("a", "disconnect");
        assert_eq!(st.owner_and_generation(wid), (None, 7));

        // 7. cleanup_closed_window
        st.acquire_window("b", &win, None).unwrap();
        assert_eq!(st.owner_and_generation(wid), (Some("b"), 8));
        st.cleanup_closed_window(wid);
        assert_eq!(st.owner_and_generation(wid), (None, 9));
    }

    #[test]
    fn text_matching_respects_protection_redacted_mode_case_and_japanese() {
        let root = make_node(
            "root",
            "",
            None,
            FieldProtection::Public,
            vec![
                make_node("pw", "SecretLabel", Some("topsecret"), FieldProtection::Protected, vec![]),
                make_node("unk", "UnknownLabel", Some("mystery"), FieldProtection::Unknown, vec![]),
                make_node("red", "[REDACTED] text", Some("ok [REDACTED]"), FieldProtection::Public, vec![]),
                make_node("jp", "  保存完了  ", Some("Status: Ready"), FieldProtection::Public, vec![]),
            ],
        );
        // Protected / Unknown / [REDACTED] / automation_id must never match.
        assert!(!tree_contains_text(&root, "SecretLabel", WaitMatchMode::Contains, false));
        assert!(!tree_contains_text(&root, "topsecret", WaitMatchMode::Contains, false));
        assert!(!tree_contains_text(&root, "UnknownLabel", WaitMatchMode::Contains, false));
        assert!(!tree_contains_text(&root, "mystery", WaitMatchMode::Contains, false));
        assert!(!tree_contains_text(&root, "text", WaitMatchMode::Contains, false));
        assert!(!tree_contains_text(&root, "ok", WaitMatchMode::Contains, false));
        assert!(!tree_contains_text(&root, "auto_id_secret", WaitMatchMode::Contains, false));

        // Public Japanese + English, exact trim, case_sensitive.
        assert!(tree_contains_text(&root, "保存完了", WaitMatchMode::Exact, true));
        assert!(tree_contains_text(&root, "  保存完了 ", WaitMatchMode::Exact, false));
        assert!(tree_contains_text(&root, "status: ready", WaitMatchMode::Exact, false));
        assert!(!tree_contains_text(&root, "status: ready", WaitMatchMode::Exact, true));
        assert!(tree_contains_text(&root, "Ready", WaitMatchMode::Contains, true));
    }

    #[test]
    fn wait_until_appears_disappears_incomplete_and_secret_non_echo() {
        let win = make_window(1, "Editor");
        let wid = win.window_id;
        let backend = MockWaitBackend::new(win.clone());
        let rt = test_runtime(backend);
        rt.assign_window("a", wid, None, None, None, None, true).unwrap();

        // 1. Appears on poll 3 (even if incomplete tree has public matching node).
        rt.backend().push_poll(move |_| {
            Ok(make_tree(wid, true, make_node("r", "Loading", None, FieldProtection::Public, vec![])))
        });
        rt.backend().push_poll(move |_| {
            Ok(make_tree(wid, false, make_node("r", "Still loading", None, FieldProtection::Public, vec![])))
        });
        rt.backend().push_poll(move |_| {
            Ok(make_tree(wid, false, make_node("r", "Done: 保存完了", None, FieldProtection::Public, vec![])))
        });
        let cond = WaitCondition::TextAppears {
            text: "保存完了".into(),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        };
        let out = rt
            .wait_until(
                "a",
                None,
                wid,
                &cond,
                WaitOptions {
                    timeout_ms: 2_000,
                    poll_interval_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out.status, WaitStatus::Met);
        assert_eq!(out.polls, 3);
        let serialized = serde_json::to_string(&out).unwrap();
        assert!(!serialized.contains("保存完了"));
        assert!(!serialized.contains("Done:"));

        // 2. Disappears must NEVER succeed on incomplete trees or read errors.
        *rt.backend().default_tree.lock().unwrap() = Some(Ok(make_tree(
            wid,
            false,
            make_node("r", "Gone", None, FieldProtection::Public, vec![]),
        )));
        let dis = WaitCondition::TextDisappears {
            text: "Loading".into(),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        };
        let out = rt
            .wait_until(
                "a",
                None,
                wid,
                &dis,
                WaitOptions {
                    timeout_ms: 250,
                    poll_interval_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out.status, WaitStatus::Timeout);
        assert_eq!(out.timeout_reason, Some(WaitTimeoutReason::IncompleteTree));
        assert!(out.incomplete_polls >= 1);
        assert_eq!(out.last_error.as_deref(), Some("ui_tree_incomplete"));

        // 3. Disappears succeeds once a complete tree arrives with 0 matches.
        rt.backend().push_poll(move |_| {
            Err(CoreError::BackendExecutionFailed {
                backend: "mock".into(),
                message: "timeout".into(),
            })
        });
        rt.backend().push_poll(move |_| {
            Ok(make_tree(wid, false, make_node("r", "Other", None, FieldProtection::Public, vec![])))
        });
        rt.backend().push_poll(move |_| {
            Ok(make_tree(wid, true, make_node("r", "Other", None, FieldProtection::Public, vec![])))
        });
        let out = rt
            .wait_until(
                "a",
                None,
                wid,
                &dis,
                WaitOptions {
                    timeout_ms: 2_000,
                    poll_interval_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out.status, WaitStatus::Met);
        assert_eq!(out.polls, 3);
    }

    #[test]
    fn wait_until_boundaries_zero_timeout_1ms_no_inflation_post_deadline_and_wrong_window_id() {
        let win = make_window(2, "Boundary");
        let wid = win.window_id;
        let other_wid = WindowId::new(999, 100, 200);
        let rt = test_runtime(MockWaitBackend::new(win));
        rt.assign_window("a", wid, None, None, None, None, true).unwrap();

        // 1. timeout_ms = 0 performs exactly 1 poll and calls `resolve_window_with_deadline`.
        rt.backend().resolved_deadlines.lock().unwrap().clear();
        *rt.backend().default_tree.lock().unwrap() = Some(Ok(make_tree(
            wid,
            true,
            make_node("r", "Nothing", None, FieldProtection::Public, vec![]),
        )));
        let cond = WaitCondition::TextAppears {
            text: "Target".into(),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        };
        let out = rt
            .wait_until(
                "a",
                None,
                wid,
                &cond,
                WaitOptions {
                    timeout_ms: 0,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out.status, WaitStatus::Timeout);
        assert_eq!(out.polls, 1);
        {
            let res_deadlines = rt.backend().resolved_deadlines.lock().unwrap();
            assert_eq!(res_deadlines.len(), 1);
            assert!(res_deadlines[0] <= Duration::from_millis(WAIT_SINGLE_POLL_CAP_MS));
        }

        // 2. Mismatched `tree.window_id` is rejected (never returns Met).
        *rt.backend().default_tree.lock().unwrap() = Some(Ok(make_tree(
            other_wid,
            true,
            make_node("r", "Target", None, FieldProtection::Public, vec![]),
        )));
        let out = rt
            .wait_until(
                "a",
                None,
                wid,
                &cond,
                WaitOptions {
                    timeout_ms: 0,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out.status, WaitStatus::Timeout);
        assert_eq!(out.last_error.as_deref(), Some("ui_tree_read_failed"));

        // 3. Deterministic pure-function check: 1ms remaining budget never inflates to 100ms,
        //    even without relying on OS scheduler timing.
        let t0 = Instant::now();
        assert_eq!(
            compute_poll_deadline(t0, t0 + Duration::from_millis(1), 1),
            Some(t0 + Duration::from_millis(1)),
            "1ms timeout must yield exact 1ms poll deadline without inflation"
        );
        assert_eq!(
            compute_poll_deadline(
                t0 + Duration::from_millis(49),
                t0 + Duration::from_millis(50),
                50
            ),
            Some(t0 + Duration::from_millis(50)),
            "1ms remaining out of 50ms must not inflate"
        );
        assert_eq!(
            compute_poll_deadline(t0, t0 + Duration::from_millis(5_000), 5_000),
            Some(t0 + Duration::from_millis(WAIT_SINGLE_POLL_CAP_MS)),
            "long timeout must cap single poll at WAIT_SINGLE_POLL_CAP_MS"
        );
        assert_eq!(
            compute_poll_deadline(
                t0 + Duration::from_millis(5_000),
                t0 + Duration::from_millis(5_000),
                5_000
            ),
            None,
            "expired deadline must return None"
        );
        assert_eq!(
            compute_poll_deadline(t0, t0, 0),
            Some(t0 + Duration::from_millis(WAIT_SINGLE_POLL_CAP_MS)),
            "timeout_ms == 0 allows one immediate bounded poll"
        );

        // End-to-end 1ms timeout check (non-flaky even if scheduler consumes >=1ms before poll 1).
        rt.backend().observed_deadlines.lock().unwrap().clear();
        *rt.backend().default_tree.lock().unwrap() = Some(Ok(make_tree(
            wid,
            true,
            make_node("r", "StillLoading", None, FieldProtection::Public, vec![]),
        )));
        let out_1ms = rt
            .wait_until(
                "a",
                None,
                wid,
                &cond,
                WaitOptions {
                    timeout_ms: 1,
                    poll_interval_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out_1ms.status, WaitStatus::Timeout);
        if let Some(&first_budget_1ms) = rt.backend().observed_deadlines.lock().unwrap().first() {
            assert!(
                first_budget_1ms <= Duration::from_millis(1),
                "remaining 1ms budget must never inflate to 100ms, got {:?}",
                first_budget_1ms
            );
        }

        // 4. Match returned AFTER absolute deadline MUST return Timeout (not Met),
        //    and `resolve_window_with_deadline` receives a bounded deadline.
        rt.backend().resolved_deadlines.lock().unwrap().clear();
        rt.backend().push_poll(move |_| {
            thread::sleep(Duration::from_millis(25));
            Ok(make_tree(
                wid,
                true,
                make_node("r", "Target", None, FieldProtection::Public, vec![]),
            ))
        });
        let out = rt
            .wait_until(
                "a",
                None,
                wid,
                &cond,
                WaitOptions {
                    timeout_ms: 5,
                    poll_interval_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out.status, WaitStatus::Timeout);
        let first_res = rt.backend().resolved_deadlines.lock().unwrap().first().copied();
        if let Some(d) = first_res {
            assert!(
                d <= Duration::from_millis(5),
                "resolve_window_with_deadline must receive bounded poll deadline, got {:?}",
                d
            );
        }
    }

    #[test]
    fn wait_until_detects_mid_read_reacquire_pause_resume_liveness_and_stub_error() {
        let win = make_window(3, "Race");
        let wid = win.window_id;
        let rt = Arc::new(test_runtime(MockWaitBackend::new(win.clone())));
        rt.assign_window("a", wid, None, None, None, None, true).unwrap();

        let cond = WaitCondition::TextAppears {
            text: "Ready".into(),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        };

        // 1. Mid-read release + immediate re-acquire must prevent `Met` -> OwnershipLost.
        let rt_clone = Arc::clone(&rt);
        let win_clone = win.clone();
        rt.backend().push_poll(move |_| {
            rt_clone.release_window("a", wid).unwrap();
            rt_clone.acquire_window("a", win_clone.window_id, None).unwrap();
            Ok(make_tree(wid, true, make_node("r", "Ready", None, FieldProtection::Public, vec![])))
        });
        let out = rt.wait_until("a", None, wid, &cond, WaitOptions::default()).unwrap();
        assert_eq!(out.status, WaitStatus::OwnershipLost);
        assert!(out.stop_required);

        // 2. Mid-read pause + immediate resume must prevent `Met` -> OwnershipLost.
        let rt_clone = Arc::clone(&rt);
        rt.backend().push_poll(move |_| {
            rt_clone.pause("a");
            rt_clone.resume("a").unwrap();
            Ok(make_tree(wid, true, make_node("r", "Ready", None, FieldProtection::Public, vec![])))
        });
        let out = rt.wait_until("a", None, wid, &cond, WaitOptions::default()).unwrap();
        assert_eq!(out.status, WaitStatus::OwnershipLost);

        // 3. WindowLiveness::Unknown must NOT falsely report window_closed,
        //    and `window_liveness_with_deadline` receives a bounded deadline.
        rt.backend().windows.lock().unwrap().clear();
        rt.backend().liveness_deadlines.lock().unwrap().clear();
        *rt.backend().liveness.lock().unwrap() = WindowLiveness::Unknown;
        let out = rt
            .wait_until(
                "a",
                None,
                wid,
                &cond,
                WaitOptions {
                    timeout_ms: 120,
                    poll_interval_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(out.status, WaitStatus::Timeout);
        assert_eq!(out.last_error.as_deref(), Some("window_resolve_transient"));
        {
            let liveness_dls = rt.backend().liveness_deadlines.lock().unwrap();
            assert!(
                !liveness_dls.is_empty() && liveness_dls[0] <= Duration::from_millis(120),
                "window_liveness_with_deadline must receive bounded deadline, got {:?}",
                *liveness_dls
            );
        }

        // 4. WindowLiveness::Closed reports window_closed immediately.
        *rt.backend().liveness.lock().unwrap() = WindowLiveness::Closed;
        let out = rt.wait_until("a", None, wid, &cond, WaitOptions::default()).unwrap();
        assert_eq!(out.status, WaitStatus::WindowClosed);
        assert!(out.stop_required);

        // 5. StubPlatformBackend returns NoCompatibleBackend -> immediate Error (1 poll, no retry).
        let stub_rt = test_runtime(StubPlatformBackend::new("stub"));
        stub_rt.backend().register_window(win.clone());
        stub_rt.assign_window("a", wid, None, None, None, None, true).unwrap();
        let out = stub_rt.wait_until("a", None, wid, &cond, WaitOptions::default()).unwrap();
        assert_eq!(out.status, WaitStatus::Error);
        assert_eq!(out.error_code.as_deref(), Some("backend_unavailable"));
        assert_eq!(out.polls, 1);
    }

    #[test]
    fn wait_until_wakes_promptly_on_emergency_stop_human_pause_and_enforces_concurrency_limit() {
        let w1 = make_window(10, "W1");
        let w2 = make_window(11, "W2");
        let w3 = make_window(12, "W3");
        let rt = Arc::new(test_runtime(MockWaitBackend::new(w1.clone())));
        rt.backend().windows.lock().unwrap().push(w2.clone());
        rt.backend().windows.lock().unwrap().push(w3.clone());
        *rt.backend().default_tree.lock().unwrap() = Some(Ok(make_tree(
            w1.window_id,
            true,
            make_node("r", "Idle", None, FieldProtection::Public, vec![]),
        )));
        rt.assign_window("a1", w1.window_id, None, None, None, None, true).unwrap();
        rt.assign_window("a2", w2.window_id, None, None, None, None, true).unwrap();
        rt.assign_window("a3", w3.window_id, None, None, None, None, true).unwrap();

        let cond = WaitCondition::TextAppears {
            text: "Never".into(),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        };
        let long_opts = WaitOptions {
            timeout_ms: 5_000,
            poll_interval_ms: 2_000,
            ..Default::default()
        };

        // Hold 2 concurrent waits, verify duplicate (a1, w1) and global 3rd (a3, w3) fail immediately.
        let rt1 = Arc::clone(&rt);
        let rt2 = Arc::clone(&rt);
        let c1 = cond.clone();
        let c2 = cond.clone();
        let h1 = thread::spawn(move || rt1.wait_until("a1", None, w1.window_id, &c1, long_opts));
        let h2 = thread::spawn(move || rt2.wait_until("a2", None, w2.window_id, &c2, long_opts));

        let spin_end = Instant::now() + Duration::from_secs(2);
        while (!rt.has_active_wait("a1", w1.window_id) || !rt.has_active_wait("a2", w2.window_id))
            && Instant::now() < spin_end
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(rt.has_active_wait("a1", w1.window_id));
        assert!(rt.has_active_wait("a2", w2.window_id));

        // Duplicate same (agent, window) rejected.
        let dup = rt.wait_until("a1", None, w1.window_id, &cond, long_opts);
        assert!(matches!(dup, Err(CoreError::PermissionDenied { ref operation, .. }) if operation == "wait_limit_exceeded"));
        // Global 3rd wait rejected.
        let third = rt.wait_until("a3", None, w3.window_id, &cond, long_opts);
        assert!(matches!(third, Err(CoreError::PermissionDenied { ref operation, .. }) if operation == "wait_limit_exceeded"));

        // Human intervention wakes a1 quickly.
        let t_stop = Instant::now();
        let mut base_sample = HumanActivitySample::from_platform(
            0,
            Some(w1.window_id.native_id()),
            Some(PointI32::new(50, 50)),
            Some(w1.window_id.native_id()),
            EngineState::now_ms(),
        );
        base_sample.mouse_button_active = Some(false);
        rt.inject_human_sample(base_sample);
        let mut click_sample = HumanActivitySample::from_platform(
            10,
            Some(w1.window_id.native_id()),
            Some(PointI32::new(50, 50)),
            Some(w1.window_id.native_id()),
            EngineState::now_ms() + 10,
        );
        click_sample.mouse_button_active = Some(true);
        rt.inject_human_sample(click_sample);
        let r1 = h1.join().unwrap().unwrap();
        assert_eq!(r1.status, WaitStatus::Paused);
        assert_eq!(r1.pause_reason, Some(WaitPauseReason::PausedByHuman));
        assert!(t_stop.elapsed() < Duration::from_millis(500));

        // Emergency stop wakes a2 quickly.
        let t_em = Instant::now();
        rt.emergency_stop("test");
        let r2 = h2.join().unwrap().unwrap();
        assert_eq!(r2.status, WaitStatus::EmergencyStopped);
        assert!(t_em.elapsed() < Duration::from_millis(500));

        // After guards drop & reset, a3 can wait again.
        rt.reset_emergency_stop();
        let r3 = rt
            .wait_until(
                "a3",
                None,
                w3.window_id,
                &cond,
                WaitOptions {
                    timeout_ms: 0,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r3.status, WaitStatus::Timeout);

        // Input validation checks.
        assert!(WaitCondition::TextAppears {
            text: "   ".into(),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        }
        .validate()
        .is_err());
        assert!(WaitCondition::TextAppears {
            text: "a".repeat(257),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        }
        .validate()
        .is_err());
        assert!(WaitCondition::TextAppears {
            text: "[REDACTED]".into(),
            match_mode: WaitMatchMode::Contains,
            case_sensitive: false,
        }
        .validate()
        .is_err());
        assert!(WaitOptions {
            timeout_ms: 30_001,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(WaitOptions {
            poll_interval_ms: 50,
            ..Default::default()
        }
        .validate()
        .is_err());
        let _ = AtomicBool::new(false);
        let _ = LockWaitPolicy::FailFast;
    }
}
