use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crunch_mouse_core::{
    compute_image_diff, CoreError, DispatchCheck, ExecutionOutcome, RectI32, UiElementNode,
    UiTreeSnapshot, VerificationStatus, WindowInfo,
};
use serde::{Deserialize, Serialize};

use crate::{MouseRuntime, PlatformBackend};

/// An explicit postcondition takes precedence over generic UI changes or transport receipts.
/// Values are compared in memory and never copied into audit evidence.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionExpectation {
    TitleEquals { value: String },
    TitleChanged,
    ElementValue { element_id: String, value: String },
    ToggleState { element_id: String, value: String },
    ElementEnabled { element_id: String, value: bool },
    RegionChanged { rect: RectI32 },
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct ActionOptions {
    pub expect: Option<ActionExpectation>,
    pub timeout_ms: Option<u64>,
    pub tree_id: Option<String>,
}

#[derive(Clone)]
pub(crate) struct TreeStamp {
    pub background_confirmed: bool,
    pub agent: String,
    pub adapter: Option<std::sync::Weak<dyn crunch_mouse_core::AppAdapter>>,
    pub title_hash: u64,
    pub cursor: Option<String>,
    pub window: crunch_mouse_core::WindowId,
    pub depth: usize,
    pub limit: usize,
    pub generation: (u64, u64),
    pub identity: u64,
    pub created: Instant,
}

pub(crate) fn tree_identity(tree: &UiTreeSnapshot) -> u64 {
    fn walk(node: &UiElementNode, hash: &mut impl Hasher) {
        node.element_id.hash(hash);
        node.name.hash(hash);
        node.automation_id.hash(hash);
        node.control_type.hash(hash);
        node.class_name.hash(hash);
        node.bounding_rect.hash(hash);
        node.enabled.hash(hash);
        node.children.len().hash(hash);
        for child in &node.children {
            walk(child, hash);
        }
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    tree.window_id.hash(&mut hash);
    walk(&tree.root, &mut hash);
    hash.finish()
}

pub(crate) fn unique_element<'a>(root: &'a UiElementNode, id: &str) -> Option<&'a UiElementNode> {
    let mut pending = vec![root];
    let mut matched = None;
    while let Some(node) = pending.pop() {
        let hit = if let Some(aid) = id.strip_prefix("aid:") {
            !aid.is_empty() && node.automation_id == aid
        } else if let Some(name) = id.strip_prefix("name:") {
            !name.is_empty() && node.name == name
        } else {
            !id.is_empty() && node.element_id == id
        };
        if hit && matched.replace(node).is_some() {
            return None;
        }
        pending.extend(&node.children);
    }
    matched
}

impl ActionExpectation {
    pub(crate) fn needs_tree(&self) -> bool {
        matches!(
            self,
            Self::ElementValue { .. } | Self::ToggleState { .. } | Self::ElementEnabled { .. }
        )
    }

    pub(crate) fn validate(&self, window: &WindowInfo) -> Result<(), CoreError> {
        let valid = match self {
            Self::RegionChanged { rect } => {
                rect.left >= 0
                    && rect.top >= 0
                    && rect.right > rect.left
                    && rect.bottom > rect.top
                    && rect.right <= window.client_rect.width()
                    && rect.bottom <= window.client_rect.height()
            }
            Self::ElementValue { element_id, value } => {
                !element_id.is_empty() && value != "[REDACTED]"
            }
            Self::ElementEnabled { element_id, .. } => !element_id.is_empty(),
            Self::ToggleState { element_id, value } => {
                !element_id.is_empty() && matches!(value.as_str(), "on" | "off" | "indeterminate")
            }
            _ => true,
        };
        if valid {
            Ok(())
        } else {
            Err(CoreError::InvalidCoordinate {
            reason: "Invalid postcondition. No input sent. / 確認条件が無効なため入力しませんでした。".into(),
        })
        }
    }

    fn matches_tree(&self, tree: &UiTreeSnapshot) -> bool {
        match self {
            Self::ElementValue { element_id, value } => unique_element(&tree.root, element_id)
                .is_some_and(|n| {
                    n.value.as_deref() == Some(value.as_str()) && value != "[REDACTED]"
                }),
            Self::ToggleState { element_id, value } => unique_element(&tree.root, element_id)
                .is_some_and(|n| n.toggle_state.as_deref() == Some(value.as_str())),
            Self::ElementEnabled { element_id, value } => unique_element(&tree.root, element_id)
                .is_some_and(|n| {
                    n.enabled == *value
                        && !n.supported_patterns.iter().any(|s| s == "StateUnavailable")
                }),
            _ => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct BeforeAction {
    pub cdp: bool,
    pub digest: Option<u64>,
    pub pixels: Option<(u32, u32, Vec<u8>)>,
    pub roi: Option<RectI32>,
}

impl<B: PlatformBackend> MouseRuntime<B> {
    /// Poll only the requested observation, starting immediately. Never retry an input.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn verify_dispatch(
        &self,
        agent_id: &str,
        cursor_id: &str,
        live: &WindowInfo,
        before: &BeforeAction,
        outcome: &mut ExecutionOutcome,
        options: &ActionOptions,
        check: &DispatchCheck<'_>,
    ) {
        let expected = options.expect.as_ref();
        let timeout = options
            .timeout_ms
            .unwrap_or(if expected.is_some() { 250 } else { 25 })
            .min(5000);
        let end = Instant::now() + Duration::from_millis(timeout);
        let mut delay = Duration::from_millis(8);
        let mut interrupted = false;
        let mut attempts = 0;
        loop {
            if check().is_err() {
                interrupted = true;
                break;
            }
            let Ok(current) = self.resolve_window(live.window_id) else {
                break;
            };
            if current.app_name != live.app_name || current.window_id != live.window_id {
                break;
            }
            let matched = match expected {
                Some(ActionExpectation::TitleEquals { value }) => current.title == *value,
                Some(ActionExpectation::TitleChanged) => {
                    !current.title.is_empty() && current.title != live.title
                }
                Some(condition) if condition.needs_tree() => self
                    .read_tree(agent_id, Some(cursor_id), live.window_id, 12, 512)
                    .is_ok_and(|tree| condition.matches_tree(&tree)),
                _ => {
                    if current.client_rect != live.client_rect || current.dpi != live.dpi {
                        break;
                    }
                    let tree_changed = before.digest.is_some_and(|old| {
                        self.backend()
                            .compute_ui_tree_digest(&current)
                            .is_some_and(|new| new != old)
                    });
                    if tree_changed {
                        outcome.verification = VerificationStatus::Verified {
                            evidence: "uia_tree_digest_changed".into(),
                        };
                        return;
                    }
                    if check().is_err() {
                        interrupted = true;
                        break;
                    }
                    // Only a fresh observation of this region can satisfy a pixel postcondition.
                    outcome.diff = None;
                    if let Some((w, h, pixels)) = &before.pixels {
                        if let Some((aw, ah, after)) = self.verification_pixels(&current, before) {
                            if (*w, *h) == (aw, ah) {
                                outcome.diff = compute_image_diff(pixels, &after, *w, *h);
                            }
                        }
                    }
                    outcome.diff.as_ref().is_some_and(|d| d.meaningful_change)
                }
            };
            if matched {
                outcome.verification = VerificationStatus::Verified {
                    evidence: if expected.is_some() {
                        "Expected state observed / 指定した状態を確認しました".into()
                    } else {
                        "image_diff_changed".into()
                    },
                };
                return;
            }
            attempts += 1;
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || (expected.is_none()
                    && (attempts >= 2 || (before.digest.is_none() && before.pixels.is_none())))
            {
                break;
            }
            let wait = if expected.is_none() {
                remaining
            } else {
                delay.min(remaining)
            };
            if self.wait_for_agent(agent_id, wait).is_err() {
                interrupted = true;
                break;
            }
            delay = (delay * 2).min(Duration::from_millis(64));
        }
        outcome.verification = VerificationStatus::Unverified {
            reason: if interrupted {
                "Sent once. Verification interrupted. / 一度送信し、結果の確認を中断しました。"
            } else {
                "Sent once. Result unconfirmed. / 一度送信しましたが、結果を確認できませんでした。"
            }
            .into(),
        };
    }
}
