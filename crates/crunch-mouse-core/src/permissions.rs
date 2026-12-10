use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::window::WindowId;

/// Granular operations controllable per agent (FR-024).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowedOp {
    Move,
    Click,
    DoubleClick,
    MouseDownUp,
    Drag,
    Scroll,
    TypeText,
    PressKey,
    KeyCombo,
    InvokeElement,
    Screenshot,
    ReadUiTree,
    ClipboardRead,
    ClipboardWrite,
    SpawnProcess,
    PhysicalInput,
}

impl AllowedOp {
    /// Standard non-interfering GUI operation set for STRICT_ISOLATED agents.
    pub fn default_isolated_set() -> HashSet<Self> {
        [
            Self::Move,
            Self::Click,
            Self::DoubleClick,
            Self::MouseDownUp,
            Self::Drag,
            Self::Scroll,
            Self::TypeText,
            Self::PressKey,
            Self::KeyCombo,
            Self::InvokeElement,
            Self::Screenshot,
            Self::ReadUiTree,
        ]
        .into_iter()
        .collect()
    }
}

/// Sensitive action categories that may require explicit human approval (FR-025 seam).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitiveActionCategory {
    FileDelete,
    ExternalTransmit,
    Purchase,
    SoftwareInstall,
    AdminElevation,
    SystemSettings,
    CredentialAccess,
}

/// Engine-enforced permissions for an AI agent (FR-024).
///
/// Permissions are strictly enforced by the engine and can NEVER be altered by
/// untrusted data read from windows, UI Automation trees, or screenshots (FR-026).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPermissions {
    /// Optional allowlist of lowercase executable names (e.g. `["notepad.exe"]`).
    pub allowed_apps: Option<Vec<String>>,
    /// Denylist of lowercase executable names always blocked for this agent.
    pub denied_apps: Vec<String>,
    /// Optional explicit allowlist of windows.
    pub allowed_windows: Option<Vec<WindowId>>,
    /// Permitted operation kinds.
    pub allowed_ops: HashSet<AllowedOp>,
    /// Whether capturing full desktop/monitor (outside acquired window) is permitted.
    pub allow_capture_desktop: bool,
    pub allow_clipboard: bool,
    pub allow_spawn_process: bool,
    pub allow_physical_input: bool,
}

/// Default sensitive / privileged / authentication processes always denied by default
/// across Windows, Linux, and macOS (FR-024).
pub fn default_denied_apps() -> Vec<String> {
    vec![
        // Windows UAC / credentials / LSA
        "consent.exe".to_string(),
        "credentialuibroker.exe".to_string(),
        "lsass.exe".to_string(),
        // Linux PolicyKit / privilege elevation / keyring prompts
        "pkexec".to_string(),
        "polkit-gnome-authentication-agent-1".to_string(),
        "polkit-kde-authentication-agent-1".to_string(),
        "lxpolkit".to_string(),
        "mate-polkit".to_string(),
        "xfce-polkit".to_string(),
        "gcr-prompter".to_string(),
        "sudo".to_string(),
        // macOS TCC / authentication / login window
        "SecurityAgent".to_string(),
        "loginwindow".to_string(),
        "CoreServicesUIAgent".to_string(),
        "UserNotificationCenter".to_string(),
        "authorizationhost".to_string(),
    ]
}

impl Default for AgentPermissions {
    fn default() -> Self {
        Self {
            allowed_apps: None,
            denied_apps: default_denied_apps(),
            allowed_windows: None,
            allowed_ops: AllowedOp::default_isolated_set(),
            allow_capture_desktop: false,
            allow_clipboard: false,
            allow_spawn_process: false,
            allow_physical_input: false,
        }
    }
}

impl AgentPermissions {
    pub fn allows_app(&self, app_name: &str) -> bool {
        let lower = app_name.to_ascii_lowercase();
        if self
            .denied_apps
            .iter()
            .any(|d| d.to_ascii_lowercase() == lower)
        {
            return false;
        }
        if let Some(ref allowlist) = self.allowed_apps {
            return allowlist.iter().any(|a| a.to_ascii_lowercase() == lower);
        }
        true
    }

    pub fn allows_window(&self, window_id: WindowId) -> bool {
        if let Some(ref allowlist) = self.allowed_windows {
            return allowlist.contains(&window_id);
        }
        true
    }

    pub fn allows_op(&self, op: AllowedOp) -> bool {
        match op {
            AllowedOp::ClipboardRead | AllowedOp::ClipboardWrite => {
                self.allow_clipboard && self.allowed_ops.contains(&op)
            }
            AllowedOp::SpawnProcess => self.allow_spawn_process && self.allowed_ops.contains(&op),
            AllowedOp::PhysicalInput => self.allow_physical_input && self.allowed_ops.contains(&op),
            _ => self.allowed_ops.contains(&op),
        }
    }
}

/// Wrapper marking data scraped from external windows/screens as untrusted (FR-026).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntrustedData<T> {
    pub untrusted_external_data: bool,
    pub source: String,
    pub value: T,
}

impl<T> UntrustedData<T> {
    pub fn new(source: impl Into<String>, value: T) -> Self {
        Self {
            untrusted_external_data: true,
            source: source.into(),
            value,
        }
    }
}
