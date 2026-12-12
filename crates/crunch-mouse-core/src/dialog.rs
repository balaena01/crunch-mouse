use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::window::{WindowId, WindowInfo};

/// Classification of child/owned dialogs spawned by an acquired application (FR-015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogKind {
    ConfirmDialog,
    FileDialog,
    ErrorDialog,
    PopupMenu,
    OwnedWindow,
    ElevatedOrSystem,
}

/// Metadata describing an owned dialog or popup window discovered for a parent window (FR-015).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogInfo {
    pub window_id: WindowId,
    pub canonical_id: String,
    pub owner_window_id: Option<WindowId>,
    pub pid: u32,
    pub app_name: String,
    pub title: String,
    pub class_name: String,
    pub kind: DialogKind,
    pub is_elevated: Option<bool>,
    pub is_system_dialog: bool,
    pub eligible_for_inheritance: bool,
    pub denial_reason: Option<String>,
}

impl DialogInfo {
    /// Bind discovery to a live window before assigning ownership. Only a known,
    /// unchanged elevation can be evaluated by the inheritance policy.
    pub fn validate_live_target(
        &self,
        parent: WindowId,
        live: &WindowInfo,
    ) -> Result<(), CoreError> {
        if self.window_id == parent
            || self.window_id != live.window_id
            || self.window_id.native_id() != live.native_id()
            || self.window_id.process_start_time_100ns != live.process_start_time_100ns
            || self.window_id.pid != live.pid
            || self.pid != live.pid
            || self.app_name != live.app_name
            || self.class_name != live.class_name
            || live.is_elevated.is_none()
            || live.is_elevated != self.is_elevated
            || parent.process_start_time_100ns != self.window_id.process_start_time_100ns
        {
            return Err(CoreError::TargetMismatch);
        }
        Ok(())
    }
}

/// Opt-in policy controlling whether an agent holding a parent window may inherit
/// operational ownership of non-elevated owned dialogs (FR-015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogInheritancePolicy {
    pub enabled: bool,
    pub allow_owned_dialogs: bool,
    pub allow_popup_menus: bool,
}

impl Default for DialogInheritancePolicy {
    fn default() -> Self {
        Self {
            enabled: false, // Opt-in by default
            allow_owned_dialogs: true,
            allow_popup_menus: true,
        }
    }
}

const SYSTEM_SENSITIVE_APPS: [&str; 6] = [
    "consent.exe",
    "credentialuibroker.exe",
    "lsass.exe",
    "winlogon.exe",
    "csrss.exe",
    "smartscreen.exe",
];

/// Evaluates whether `dialog` is eligible for automatic permission inheritance from `parent_window_id` (FR-015).
///
/// Strictly forbids inheriting elevated dialogs, system-wide dialogs, UAC prompts,
/// or windows owned by a different parent/process.
pub fn validate_dialog_inheritance(
    policy: DialogInheritancePolicy,
    parent_window_id: WindowId,
    dialog: &DialogInfo,
) -> Result<(), CoreError> {
    // Opting in cannot override elevation. Report the permanent denial first.
    if dialog.is_elevated == Some(true) {
        return Err(CoreError::DialogInheritanceDenied {
            parent_window: parent_window_id,
            dialog_window: dialog.window_id,
            reason: "elevated dialogs never inherit permissions automatically".into(),
        });
    }
    if dialog.is_elevated.is_none() {
        return Err(CoreError::TargetMismatch);
    }
    if !policy.enabled {
        return Err(CoreError::DialogInheritanceDenied {
            parent_window: parent_window_id,
            dialog_window: dialog.window_id,
            reason: "dialog inheritance is disabled (opt-in required)".into(),
        });
    }
    if dialog.is_system_dialog || dialog.kind == DialogKind::ElevatedOrSystem {
        return Err(CoreError::DialogInheritanceDenied {
            parent_window: parent_window_id,
            dialog_window: dialog.window_id,
            reason: "system-level dialogs never inherit permissions automatically".into(),
        });
    }
    let lower_app = dialog.app_name.to_ascii_lowercase();
    if SYSTEM_SENSITIVE_APPS.iter().any(|s| *s == lower_app) {
        return Err(CoreError::DialogInheritanceDenied {
            parent_window: parent_window_id,
            dialog_window: dialog.window_id,
            reason: format!("security-sensitive process '{}' cannot be auto-inherited", dialog.app_name),
        });
    }
    if dialog.owner_window_id != Some(parent_window_id) {
        return Err(CoreError::DialogInheritanceDenied {
            parent_window: parent_window_id,
            dialog_window: dialog.window_id,
            reason: "dialog is not directly owned by the acquired parent window".into(),
        });
    }
    if dialog.pid != parent_window_id.pid {
        return Err(CoreError::DialogInheritanceDenied {
            parent_window: parent_window_id,
            dialog_window: dialog.window_id,
            reason: "cross-process dialog cannot be auto-inherited".into(),
        });
    }
    match dialog.kind {
        DialogKind::PopupMenu if !policy.allow_popup_menus => {
            Err(CoreError::DialogInheritanceDenied {
                parent_window: parent_window_id,
                dialog_window: dialog.window_id,
                reason: "popup menu inheritance is disabled by policy".into(),
            })
        }
        DialogKind::ConfirmDialog
        | DialogKind::FileDialog
        | DialogKind::ErrorDialog
        | DialogKind::OwnedWindow
            if !policy.allow_owned_dialogs =>
        {
            Err(CoreError::DialogInheritanceDenied {
                parent_window: parent_window_id,
                dialog_window: dialog.window_id,
                reason: "owned dialog inheritance is disabled by policy".into(),
            })
        }
        _ => Ok(()),
    }
}
