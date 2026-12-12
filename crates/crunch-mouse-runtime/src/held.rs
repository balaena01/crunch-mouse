//! A compensating release must use the original transport, even if registration changes.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crunch_mouse_core::{
    AppAdapter, BackendKind, CoreError, HeldInputRelease, InputAction, WindowInfo,
};

use crate::{CdpBackend, PlatformBackend};

pub(crate) struct Route {
    pub window: WindowInfo,
    pub kind: BackendKind,
    pub adapter: Option<Arc<dyn AppAdapter>>,
}

pub(crate) struct HeldRoutes<B> {
    platform: Arc<B>,
    cdp: CdpBackend,
    routes: Mutex<HashMap<String, Route>>,
}

impl<B: PlatformBackend> HeldRoutes<B> {
    pub fn new(platform: Arc<B>, cdp: CdpBackend) -> Self {
        Self {
            platform,
            cdp,
            routes: Mutex::new(HashMap::new()),
        }
    }

    pub fn required_backend(
        &self,
        cursor: &str,
        window: &WindowInfo,
        adapter: Option<&Arc<dyn AppAdapter>>,
    ) -> Result<Option<BackendKind>, CoreError> {
        let routes = self.routes.lock().unwrap();
        let Some(route) = routes.get(cursor) else {
            return Ok(None);
        };
        if route.window.window_id != window.window_id
            || route.kind == BackendKind::AppAdapter
                && !route
                    .adapter
                    .as_ref()
                    .zip(adapter)
                    .is_some_and(|(previous, current)| Arc::ptr_eq(previous, current))
        {
            return Err(CoreError::TargetMismatch);
        }
        Ok(Some(route.kind))
    }

    // Called while the engine lock is held, before a stop can drain the cursor.
    pub fn update(&self, cursor: &str, route: Option<Route>) {
        let mut routes = self.routes.lock().unwrap();
        if let Some(route) = route {
            routes.insert(cursor.into(), route);
        } else {
            routes.remove(cursor);
        }
    }

    pub fn release(&self, releases: &[HeldInputRelease]) {
        for release in releases {
            let route = self.routes.lock().unwrap().remove(&release.cursor_id);
            if let Some(route) = route {
                self.release_on(&route, release);
            }
        }
    }

    pub fn release_on(&self, route: &Route, release: &HeldInputRelease) {
        if release.target_window != Some(route.window.window_id) {
            return;
        }
        match route.kind {
            BackendKind::Cdp => self.cdp.release_held(&route.window, release),
            BackendKind::AppAdapter => {
                let Some(adapter) = &route.adapter else {
                    return;
                };
                let Some(current) = self
                    .platform
                    .resolve_window(route.window.window_id, &|_| None)
                else {
                    return;
                };
                if current.window_id != route.window.window_id
                    || current.app_name != route.window.app_name
                {
                    return;
                }
                let x = release
                    .position
                    .x
                    .saturating_sub(route.window.client_rect.left);
                let y = release
                    .position
                    .y
                    .saturating_sub(route.window.client_rect.top);
                for &button in release.pressed_buttons.iter().rev() {
                    let _ = adapter.execute_checked(
                        &current,
                        &InputAction::MouseUp { x, y, button },
                        &|| Ok(()),
                    );
                }
                for key in release.held_keys.iter().rev() {
                    let _ = adapter.execute_checked(
                        &current,
                        &InputAction::KeyUp { key: key.clone() },
                        &|| Ok(()),
                    );
                }
            }
            _ => self
                .platform
                .release_held_inputs(std::slice::from_ref(release)),
        }
    }
}
