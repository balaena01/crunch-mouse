use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::coords::{PointI32, RectI32};
use crate::mode::OperationMode;
use crate::window::WindowId;

/// Resume behavior after a human intervenes in an AI-acquired window (FR-018).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum ResumePolicy {
    AutoAfterIdleMs { idle_ms: u64 },
    ExplicitResume,
    Replan,
    Abort,
}

impl Default for ResumePolicy {
    fn default() -> Self {
        Self::AutoAfterIdleMs { idle_ms: 5_000 }
    }
}

impl fmt::Display for ResumePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AutoAfterIdleMs { idle_ms } => write!(f, "auto_after_idle({idle_ms}ms)"),
            Self::ExplicitResume => write!(f, "explicit_resume"),
            Self::Replan => write!(f, "replan"),
            Self::Abort => write!(f, "abort"),
        }
    }
}

/// Sentinel coordinate representing an unavailable physical pointer position
/// (e.g. standard Wayland sessions or headless environments).
pub const UNKNOWN_CURSOR_POS: PointI32 = PointI32::new(i32::MIN, i32::MIN);

/// Snapshot of live human input state sampled non-blockingly (e.g. `GetLastInputInfo`,
/// X11 `XScreenSaverQueryInfo` / `XQueryPointer`, or macOS `CGEventSourceSecondsSinceLastEventType`).
///
/// On platforms that restrict global foreground/cursor queries (such as Wayland compositors),
/// `foreground_hwnd` / `cursor_root_hwnd` are `0` and `cursor_pos` may be `UNKNOWN_CURSOR_POS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanActivitySample {
    /// OS idle/input tick counter (wrapping u32 milliseconds).
    pub last_input_tick_ms: u32,
    /// Current OS foreground native window handle (`0` when unavailable).
    pub foreground_hwnd: u64,
    /// Current physical cursor position in desktop pixels (`UNKNOWN_CURSOR_POS` when unavailable).
    pub cursor_pos: PointI32,
    /// Root top-level native window handle directly beneath `cursor_pos`.
    /// `0` when unavailable (e.g. desktop background, Wayland, or legacy synthetic sample).
    #[serde(default)]
    pub cursor_root_hwnd: u64,
    /// Monotonic/wall timestamp when this sample was collected.
    pub sampled_at_ms: u64,
}

impl HumanActivitySample {
    /// OS-agnostic constructor that safely normalizes `Option` fields for environments
    /// (like Wayland or headless virtual displays) where foreground/pointer queries are unavailable.
    pub const fn from_platform(
        last_input_tick_ms: u32,
        foreground_window: Option<u64>,
        cursor_pos: Option<PointI32>,
        cursor_root_window: Option<u64>,
        sampled_at_ms: u64,
    ) -> Self {
        Self {
            last_input_tick_ms,
            foreground_hwnd: match foreground_window {
                Some(id) => id,
                None => 0,
            },
            cursor_pos: match cursor_pos {
                Some(pt) => pt,
                None => UNKNOWN_CURSOR_POS,
            },
            cursor_root_hwnd: match cursor_root_window {
                Some(id) => id,
                None => 0,
            },
            sampled_at_ms,
        }
    }

    /// Returns the active foreground native window ID if reported by the OS.
    pub const fn foreground_window(&self) -> Option<u64> {
        if self.foreground_hwnd == 0 {
            None
        } else {
            Some(self.foreground_hwnd)
        }
    }

    /// Returns the top-level native window ID directly under the physical pointer if available.
    pub const fn cursor_root_window(&self) -> Option<u64> {
        if self.cursor_root_hwnd == 0 {
            None
        } else {
            Some(self.cursor_root_hwnd)
        }
    }

    /// Returns the physical cursor position if reported by the OS.
    pub const fn cursor_position(&self) -> Option<PointI32> {
        if self.cursor_pos.x == UNKNOWN_CURSOR_POS.x && self.cursor_pos.y == UNKNOWN_CURSOR_POS.y {
            None
        } else {
            Some(self.cursor_pos)
        }
    }

    /// Returns true if the OS provided either foreground or pointer-window context.
    pub const fn has_window_context(&self) -> bool {
        self.foreground_hwnd != 0 || self.cursor_root_hwnd != 0
    }
}

/// Target window descriptor passed into the preemption evaluator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcquiredWindowTarget {
    pub window_id: WindowId,
    pub window_rect: RectI32,
    pub visible: bool,
    pub minimized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanPauseRecord {
    pub agent_id: String,
    pub window_id: WindowId,
    pub triggered_at_ms: u64,
    pub last_human_activity_ms: u64,
    pub policy: ResumePolicy,
    pub requires_replan: bool,
    pub aborted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreemptionTransition {
    PausedByHuman {
        agent_id: String,
        window_id: WindowId,
        policy: ResumePolicy,
        reason: String,
    },
    AutoResumed {
        agent_id: String,
        window_id: WindowId,
        idle_ms: u64,
    },
    AbortedByHuman {
        agent_id: String,
        window_id: WindowId,
    },
}

/// Pure, OS-independent human priority & auto-pause tracker (FR-018).
#[derive(Debug, Default)]
pub struct HumanPreemptionTracker {
    default_policy: ResumePolicy,
    agent_policies: HashMap<String, ResumePolicy>,
    paused_records: HashMap<String, HumanPauseRecord>,
    last_seen_input_tick: Option<u32>,
    last_seen_cursor_pos: Option<PointI32>,
}

impl HumanPreemptionTracker {
    pub fn new(default_policy: ResumePolicy) -> Self {
        Self {
            default_policy,
            ..Self::default()
        }
    }

    pub fn set_default_policy(&mut self, policy: ResumePolicy) {
        self.default_policy = policy;
    }

    pub fn set_agent_policy(&mut self, agent_id: impl Into<String>, policy: ResumePolicy) {
        self.agent_policies.insert(agent_id.into(), policy);
    }

    pub fn policy_for(&self, agent_id: &str) -> ResumePolicy {
        self.agent_policies
            .get(agent_id)
            .copied()
            .unwrap_or(self.default_policy)
    }

    pub fn pause_record(&self, agent_id: &str) -> Option<&HumanPauseRecord> {
        self.paused_records.get(agent_id)
    }

    pub(crate) fn require_explicit_resume(&mut self, agent: &str) -> bool {
        if let Some(record) = self.paused_records.get_mut(agent) {
            if matches!(record.policy, ResumePolicy::AutoAfterIdleMs { .. }) {
                record.policy = ResumePolicy::ExplicitResume;
                return true;
            }
        }
        false
    }

    pub fn clear_agent(&mut self, agent_id: &str) -> Option<HumanPauseRecord> {
        self.paused_records.remove(agent_id)
    }

    pub fn all_paused(&self) -> Vec<HumanPauseRecord> {
        let mut list: Vec<_> = self.paused_records.values().cloned().collect();
        list.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
        list
    }

    /// Evaluates a live human input sample against all currently AI-acquired windows (defaults to `StrictIsolated`).
    pub fn evaluate_sample(
        &mut self,
        sample: HumanActivitySample,
        acquired: &[(String, AcquiredWindowTarget)],
    ) -> Vec<PreemptionTransition> {
        self.evaluate_sample_with_mode(OperationMode::StrictIsolated, sample, acquired)
    }

    /// Evaluates a live human input sample against all currently AI-acquired windows (including inherited dialogs).
    ///
    /// In `STRICT_ISOLATED` mode, an agent is paused (`PausedByHuman`) **only** when human input occurs
    /// while one of that agent's acquired windows (or inherited owned dialogs) is the OS foreground window
    /// OR the actual top-level root window directly under the physical mouse cursor (`cursor_root_hwnd`).
    /// Human activity in unrelated windows (even overlapping an occluded background target) never pauses the agent.
    pub fn evaluate_sample_with_mode(
        &mut self,
        mode: OperationMode,
        sample: HumanActivitySample,
        acquired: &[(String, AcquiredWindowTarget)],
    ) -> Vec<PreemptionTransition> {
        let input_changed = self
            .last_seen_input_tick
            .is_some_and(|prev| prev != sample.last_input_tick_ms);
        let cursor_pos_known = sample.cursor_position().is_some();
        let cursor_moved = cursor_pos_known
            && self
                .last_seen_cursor_pos
                .is_some_and(|prev| prev != sample.cursor_pos);
        let first_sample = self.last_seen_input_tick.is_none();

        self.last_seen_input_tick = Some(sample.last_input_tick_ms);
        if cursor_pos_known {
            self.last_seen_cursor_pos = Some(sample.cursor_pos);
        }

        let human_active_now = input_changed || cursor_moved;
        let mut transitions = Vec::new();

        // Group targets per agent so an agent owning a main window + inherited owned dialog
        // is evaluated atomically across all of its windows.
        let mut per_agent: HashMap<&str, Vec<AcquiredWindowTarget>> = HashMap::new();
        let mut agent_order: Vec<&str> = Vec::new();
        for (agent_id, target) in acquired {
            if !per_agent.contains_key(agent_id.as_str()) {
                agent_order.push(agent_id.as_str());
            }
            per_agent
                .entry(agent_id.as_str())
                .or_default()
                .push(*target);
        }

        for agent_id in &agent_order {
            let targets = &per_agent[agent_id];
            let mut any_fg_match = false;
            let mut hit_target: Option<(WindowId, bool)> = None;

            let cursor_on_any_agent_target = sample.cursor_root_hwnd != 0
                && targets.iter().any(|t| {
                    t.visible && !t.minimized && sample.cursor_root_hwnd == t.window_id.hwnd
                });
            let cursor_on_other_window =
                sample.cursor_root_hwnd != 0 && !cursor_on_any_agent_target;

            for target in targets {
                let fg_match =
                    sample.foreground_hwnd != 0 && sample.foreground_hwnd == target.window_id.hwnd;
                if fg_match {
                    any_fg_match = true;
                }

                let cursor_on_target = if sample.cursor_root_hwnd != 0 {
                    // Exact Z-order hit test from WindowFromPoint -> GetAncestor(GA_ROOT):
                    // an occluded target window behind another app NEVER matches.
                    target.visible
                        && !target.minimized
                        && sample.cursor_root_hwnd == target.window_id.hwnd
                } else if !cursor_pos_known {
                    // Platform did not report global cursor coordinates (e.g. Wayland/headless).
                    false
                } else if mode == OperationMode::StrictIsolated
                    && sample.foreground_hwnd != 0
                    && !fg_match
                {
                    // Human is actively working in a different foreground window.
                    false
                } else {
                    target.visible
                        && !target.minimized
                        && target.window_rect.contains(sample.cursor_pos)
                };

                // In STRICT_ISOLATED, moving the mouse over an UNRELATED window (cursor_on_other_window)
                // must NOT pause the agent even if the target window happens to be foreground (e.g. UWP
                // self-activation). Genuine foreground keyboard input (!cursor_moved && input_changed)
                // or any input while the physical cursor is over the target window still pauses immediately.
                let fg_direct_interaction = if cursor_moved && cursor_on_other_window {
                    false
                } else if cursor_on_other_window {
                    fg_match && input_changed && !cursor_moved
                } else {
                    fg_match && human_active_now
                };

                let target_intervening = if first_sample {
                    false
                } else if mode == OperationMode::StrictIsolated {
                    (cursor_on_target && human_active_now) || fg_direct_interaction
                } else {
                    (fg_match && human_active_now) || (cursor_on_target && human_active_now)
                };

                if target_intervening && hit_target.is_none() {
                    hit_target = Some((target.window_id, fg_match && !cursor_on_target));
                }
            }

            if let Some((hit_wid, via_fg)) = hit_target {
                let policy = self.policy_for(agent_id);
                let reason = if via_fg {
                    "human focused and interacted with AI-acquired window".to_string()
                } else {
                    "human physical cursor interacted directly over AI-acquired window".to_string()
                };

                if let Some(existing) = self.paused_records.get_mut(*agent_id) {
                    existing.last_human_activity_ms = sample.sampled_at_ms;
                } else {
                    let rec = HumanPauseRecord {
                        agent_id: (*agent_id).to_string(),
                        window_id: hit_wid,
                        triggered_at_ms: sample.sampled_at_ms,
                        last_human_activity_ms: sample.sampled_at_ms,
                        policy,
                        requires_replan: matches!(policy, ResumePolicy::Replan),
                        aborted: matches!(policy, ResumePolicy::Abort),
                    };
                    self.paused_records.insert((*agent_id).to_string(), rec);
                    match policy {
                        ResumePolicy::Abort => {
                            transitions.push(PreemptionTransition::AbortedByHuman {
                                agent_id: (*agent_id).to_string(),
                                window_id: hit_wid,
                            });
                        }
                        _ => {
                            transitions.push(PreemptionTransition::PausedByHuman {
                                agent_id: (*agent_id).to_string(),
                                window_id: hit_wid,
                                policy,
                                reason,
                            });
                        }
                    }
                }
            } else if let Some(rec) = self.paused_records.get(*agent_id).cloned() {
                if let ResumePolicy::AutoAfterIdleMs { idle_ms } = rec.policy {
                    let elapsed = sample
                        .sampled_at_ms
                        .saturating_sub(rec.last_human_activity_ms);
                    if elapsed >= idle_ms && !any_fg_match {
                        self.paused_records.remove(*agent_id);
                        transitions.push(PreemptionTransition::AutoResumed {
                            agent_id: (*agent_id).to_string(),
                            window_id: rec.window_id,
                            idle_ms: elapsed,
                        });
                    }
                }
            }
        }

        // Also check auto-resume for any paused agent whose window was released or not in `acquired`.
        let acquired_agents: HashSet<&str> = agent_order.into_iter().collect();
        let to_resume: Vec<(String, WindowId, u64)> = self
            .paused_records
            .values()
            .filter(|rec| !acquired_agents.contains(rec.agent_id.as_str()))
            .filter_map(|rec| {
                if let ResumePolicy::AutoAfterIdleMs { idle_ms } = rec.policy {
                    let elapsed = sample
                        .sampled_at_ms
                        .saturating_sub(rec.last_human_activity_ms);
                    if elapsed >= idle_ms {
                        return Some((rec.agent_id.clone(), rec.window_id, elapsed));
                    }
                }
                None
            })
            .collect();
        for (agent_id, wid, elapsed) in to_resume {
            self.paused_records.remove(&agent_id);
            transitions.push(PreemptionTransition::AutoResumed {
                agent_id,
                window_id: wid,
                idle_ms: elapsed,
            });
        }

        transitions
    }
}
