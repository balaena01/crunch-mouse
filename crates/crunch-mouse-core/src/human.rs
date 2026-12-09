use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::coords::{PointI32, RectI32};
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

/// Snapshot of live human input state sampled non-blockingly (e.g. `GetLastInputInfo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanActivitySample {
    /// OS tick counter from `GetLastInputInfo::dwTime` (wrapping u32 milliseconds).
    pub last_input_tick_ms: u32,
    /// Current OS foreground HWND.
    pub foreground_hwnd: u64,
    /// Current physical cursor position in desktop pixels.
    pub cursor_pos: PointI32,
    /// Monotonic/wall timestamp when this sample was collected.
    pub sampled_at_ms: u64,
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

    pub fn clear_agent(&mut self, agent_id: &str) -> Option<HumanPauseRecord> {
        self.paused_records.remove(agent_id)
    }

    pub fn all_paused(&self) -> Vec<HumanPauseRecord> {
        let mut list: Vec<_> = self.paused_records.values().cloned().collect();
        list.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
        list
    }

    /// Evaluates a live human input sample against all currently AI-acquired windows.
    ///
    /// Detects human intervention when real human input occurred (`last_input_tick_ms` changed
    /// or physical cursor moved) targeting an AI-acquired window (either foreground focus on
    /// that window or physical cursor moving inside that visible window).
    pub fn evaluate_sample(
        &mut self,
        sample: HumanActivitySample,
        acquired: &[(String, AcquiredWindowTarget)],
    ) -> Vec<PreemptionTransition> {
        let input_changed = self
            .last_seen_input_tick
            .is_some_and(|prev| prev != sample.last_input_tick_ms);
        let cursor_moved = self
            .last_seen_cursor_pos
            .is_some_and(|prev| prev != sample.cursor_pos);
        let first_sample = self.last_seen_input_tick.is_none();

        self.last_seen_input_tick = Some(sample.last_input_tick_ms);
        self.last_seen_cursor_pos = Some(sample.cursor_pos);

        let human_active_now = input_changed || cursor_moved;
        let mut transitions = Vec::new();

        for (agent_id, target) in acquired {
            let fg_match = sample.foreground_hwnd != 0 && sample.foreground_hwnd == target.window_id.hwnd;
            let cursor_inside = target.visible
                && !target.minimized
                && target.window_rect.contains(sample.cursor_pos);

            // Intervention occurs when the human actively interacts with the acquired window.
            let intervening = if first_sample {
                false
            } else {
                (fg_match && human_active_now) || (cursor_inside && (cursor_moved || input_changed))
            };

            if intervening {
                let policy = self.policy_for(agent_id);
                let reason = if fg_match {
                    "human focused and interacted with AI-acquired window".to_string()
                } else {
                    "human physical cursor entered and moved inside AI-acquired window".to_string()
                };

                if let Some(existing) = self.paused_records.get_mut(agent_id) {
                    existing.last_human_activity_ms = sample.sampled_at_ms;
                } else {
                    let rec = HumanPauseRecord {
                        agent_id: agent_id.clone(),
                        window_id: target.window_id,
                        triggered_at_ms: sample.sampled_at_ms,
                        last_human_activity_ms: sample.sampled_at_ms,
                        policy,
                        requires_replan: matches!(policy, ResumePolicy::Replan),
                        aborted: matches!(policy, ResumePolicy::Abort),
                    };
                    self.paused_records.insert(agent_id.clone(), rec);
                    match policy {
                        ResumePolicy::Abort => {
                            transitions.push(PreemptionTransition::AbortedByHuman {
                                agent_id: agent_id.clone(),
                                window_id: target.window_id,
                            });
                        }
                        _ => {
                            transitions.push(PreemptionTransition::PausedByHuman {
                                agent_id: agent_id.clone(),
                                window_id: target.window_id,
                                policy,
                                reason,
                            });
                        }
                    }
                }
            } else if let Some(rec) = self.paused_records.get(agent_id).cloned() {
                if let ResumePolicy::AutoAfterIdleMs { idle_ms } = rec.policy {
                    let elapsed = sample
                        .sampled_at_ms
                        .saturating_sub(rec.last_human_activity_ms);
                    if elapsed >= idle_ms && !fg_match {
                        self.paused_records.remove(agent_id);
                        transitions.push(PreemptionTransition::AutoResumed {
                            agent_id: agent_id.clone(),
                            window_id: rec.window_id,
                            idle_ms: elapsed,
                        });
                    }
                }
            }
        }

        // Also check auto-resume for any paused agent whose window was released or not in `acquired`.
        let acquired_agents: std::collections::HashSet<&str> =
            acquired.iter().map(|(a, _)| a.as_str()).collect();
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
