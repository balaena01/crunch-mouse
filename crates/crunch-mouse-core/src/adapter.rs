use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::backend::{
    BackendCapabilities, BackendKind, DispatchCheck, ExecutionOutcome, InputAction, InputBackend,
};
use crate::error::CoreError;
use crate::permissions::AllowedOp;
use crate::window::WindowInfo;

/// Metadata describing a registered application-specific adapter plugin (FR-005 / Phase 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterInfo {
    pub adapter_id: String,
    pub name: String,
    pub matched_apps: Vec<String>,
    pub endpoint: Option<String>,
    pub non_interfering: bool,
    pub supported_ops: Vec<AllowedOp>,
    pub semantic_actions: Vec<String>,
}

/// Pluggable application-specific adapter trait (FR-005 / Phase 4).
///
/// Allows apps whose UI is opaque to Win32/UIA (e.g. Blender OpenGL/Vulkan viewports,
/// DAWs, CAD tools) to expose reliable non-interfering operations over local IPC/RPC.
pub trait AppAdapter: Send + Sync {
    fn info(&self) -> AdapterInfo;

    fn matches_window(&self, window: &WindowInfo) -> bool {
        let lower = window.app_name.to_ascii_lowercase();
        self.info()
            .matched_apps
            .iter()
            .any(|m| m.to_ascii_lowercase() == lower)
    }

    fn capabilities(&self, _window: &WindowInfo) -> BackendCapabilities {
        let info = self.info();
        BackendCapabilities {
            kind: BackendKind::AppAdapter,
            supported_ops: info.supported_ops,
            non_interfering: info.non_interfering,
            supports_unicode_text: true,
            supports_background_window: info.non_interfering,
            notes: vec![format!(
                "Application adapter '{}' ({})",
                info.name,
                info.endpoint.unwrap_or_else(|| "in-process".into())
            )],
        }
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError>;

    fn execute_checked(
        &self,
        window: &WindowInfo,
        action: &InputAction,
        check: &DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        check()?;
        self.execute(window, action)
    }
}

/// Dynamic registry of `AppAdapter` plugins that plugs straight into `BackendSelector`
/// as `BackendKind::AppAdapter` (highest priority for matched apps!).
#[derive(Default)]
pub struct AdapterRegistry {
    adapters: RwLock<Vec<Arc<dyn AppAdapter>>>,
}

impl AdapterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, adapter: Arc<dyn AppAdapter>) {
        let new_id = adapter.info().adapter_id;
        let mut guard = self.adapters.write().unwrap();
        guard.retain(|a| a.info().adapter_id != new_id);
        guard.push(adapter);
    }

    pub fn unregister(&self, adapter_id: &str) -> bool {
        let mut guard = self.adapters.write().unwrap();
        let before = guard.len();
        guard.retain(|a| a.info().adapter_id != adapter_id);
        guard.len() < before
    }

    pub fn list(&self) -> Vec<AdapterInfo> {
        self.adapters
            .read()
            .unwrap()
            .iter()
            .map(|a| a.info())
            .collect()
    }

    pub fn find_for_window(&self, window: &WindowInfo) -> Option<Arc<dyn AppAdapter>> {
        self.resolve(window).ok().flatten()
    }

    pub fn resolve(&self, window: &WindowInfo) -> Result<Option<Arc<dyn AppAdapter>>, CoreError> {
        let adapters = self.adapters.read().unwrap();
        let mut matches = adapters.iter().filter(|a| a.matches_window(window));
        let selected = matches.next().cloned();
        if matches.next().is_some() {
            return Err(CoreError::TargetMismatch);
        }
        Ok(selected)
    }
}

/// Adapter-backed `InputBackend` wrapper registered inside `Win32Runtime`.
pub struct AppAdapterBackend {
    registry: Arc<AdapterRegistry>,
}

impl AppAdapterBackend {
    pub fn new(registry: Arc<AdapterRegistry>) -> Self {
        Self { registry }
    }
}

impl InputBackend for AppAdapterBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::AppAdapter
    }

    fn capabilities(&self, window: &WindowInfo) -> BackendCapabilities {
        if let Some(adapter) = self.registry.find_for_window(window) {
            adapter.capabilities(window)
        } else {
            BackendCapabilities {
                kind: BackendKind::AppAdapter,
                supported_ops: Vec::new(),
                non_interfering: true,
                supports_unicode_text: true,
                supports_background_window: true,
                notes: vec!["No application adapter registered for this app".into()],
            }
        }
    }

    fn is_compatible(&self, window: &WindowInfo, action: &InputAction) -> bool {
        let Some(adapter) = self.registry.find_for_window(window) else {
            return false;
        };
        adapter
            .capabilities(window)
            .supported_ops
            .contains(&action.required_op())
    }

    fn execute(
        &self,
        window: &WindowInfo,
        action: &InputAction,
    ) -> Result<ExecutionOutcome, CoreError> {
        self.execute_checked(window, action, &|| Ok(()))
    }

    fn execute_checked(
        &self,
        window: &WindowInfo,
        action: &InputAction,
        check: &DispatchCheck<'_>,
    ) -> Result<ExecutionOutcome, CoreError> {
        let adapter =
            self.registry
                .resolve(window)?
                .ok_or_else(|| CoreError::NoCompatibleBackend {
                    reason: format!("no AppAdapter matched '{}'", window.app_name),
                })?;
        let caps = adapter.capabilities(window);
        if !caps.supports_strict_isolated() || !caps.supported_ops.contains(&action.required_op()) {
            return Err(CoreError::TargetMismatch);
        }
        adapter.execute_checked(window, action, check)
    }
}
