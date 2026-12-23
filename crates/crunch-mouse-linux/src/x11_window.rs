use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;

use crunch_mouse_core::{
    validate_dialog_inheritance, BackendKind, DialogInfo, DialogInheritancePolicy, DialogKind,
    MonitorInfo, PointI32, RectI32, WindowId, WindowInfo, WindowLiveness,
};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, MapState, Window};
use x11rb::rust_connection::RustConnection;

use crate::procfs::{get_process_name, get_process_start_time_100ns, is_process_elevated};

/// Separate bounded worker pool for X11 deadline-bounded window resolution and liveness
/// queries (`wait_until`), strictly isolated from `atspi::ACTIVE_ATSPI_DEADLINE_THREADS`
/// and `wayland::ACTIVE_WAYLAND_DEADLINE_THREADS` so a stalled X11 server cannot starve
/// AT-SPI2 or Wayland pools (and vice versa).
///
/// Residual limitation: `x11rb::rust_connection::RustConnection` performs blocking socket
/// I/O without a per-call timeout. If the X11 server wedges indefinitely during connect or
/// `reply()`, up to 4 worker threads remain blocked and subsequent deadline queries fail fast
/// (`None` / `WindowLiveness::Unknown`, never false `Closed`) until the X11 socket recovers
/// or closes, or the process restarts.
const MAX_ACTIVE_X11_DEADLINE_THREADS: usize = 4;

static ACTIVE_X11_DEADLINE_THREADS: AtomicUsize = AtomicUsize::new(0);

struct X11DeadlineThreadSlot;

impl X11DeadlineThreadSlot {
    fn try_acquire() -> Option<Self> {
        let mut cur = ACTIVE_X11_DEADLINE_THREADS.load(Ordering::Acquire);
        loop {
            if cur >= MAX_ACTIVE_X11_DEADLINE_THREADS {
                return None;
            }
            match ACTIVE_X11_DEADLINE_THREADS.compare_exchange(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for X11DeadlineThreadSlot {
    fn drop(&mut self) {
        ACTIVE_X11_DEADLINE_THREADS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs a synchronous X11 operation on an isolated bounded worker thread under `deadline`.
/// Returns `None` immediately without spawning when `deadline` has already expired or all
/// 4 X11 deadline slots are occupied, and returns `None` when `recv_timeout(remaining)` expires.
pub(crate) fn run_x11_with_deadline<T, F>(deadline: Instant, op: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return None;
    }
    let slot = X11DeadlineThreadSlot::try_acquire()?;
    let (tx, rx) = mpsc::sync_channel(1);
    let spawn_res = thread::Builder::new()
        .name("x11-deadline-query".into())
        .spawn(move || {
            let _slot = slot;
            let res = op();
            let _ = tx.send(res);
        });
    if spawn_res.is_err() {
        return None;
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return None;
    }
    rx.recv_timeout(rem).ok()
}

/// Cached EWMH / ICCCM atoms for a single X11 connection.
#[derive(Debug, Clone, Copy)]
pub struct X11Atoms {
    pub net_client_list: Atom,
    pub net_active_window: Atom,
    pub net_wm_name: Atom,
    pub net_wm_pid: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_hidden: Atom,
    pub utf8_string: Atom,
    pub wm_name: Atom,
    pub wm_class: Atom,
    pub wm_transient_for: Atom,
}

impl X11Atoms {
    pub fn intern(conn: &RustConnection) -> Result<Self, String> {
        let intern_one = |name: &[u8]| -> Result<Atom, String> {
            conn.intern_atom(false, name)
                .map_err(|e| format!("intern_atom send: {e}"))?
                .reply()
                .map(|r| r.atom)
                .map_err(|e| format!("intern_atom reply: {e}"))
        };
        Ok(Self {
            net_client_list: intern_one(b"_NET_CLIENT_LIST")?,
            net_active_window: intern_one(b"_NET_ACTIVE_WINDOW")?,
            net_wm_name: intern_one(b"_NET_WM_NAME")?,
            net_wm_pid: intern_one(b"_NET_WM_PID")?,
            net_wm_state: intern_one(b"_NET_WM_STATE")?,
            net_wm_state_hidden: intern_one(b"_NET_WM_STATE_HIDDEN")?,
            utf8_string: intern_one(b"UTF8_STRING")?,
            wm_name: AtomEnum::WM_NAME.into(),
            wm_class: AtomEnum::WM_CLASS.into(),
            wm_transient_for: AtomEnum::WM_TRANSIENT_FOR.into(),
        })
    }
}

/// Pure-Rust X11 connection wrapper (never depends on libxcb or C headers).
pub struct X11Client {
    pub conn: RustConnection,
    pub screen_num: usize,
    pub root: Window,
    pub atoms: X11Atoms,
    pub display_name: String,
}

impl X11Client {
    pub fn connect(display: Option<&str>) -> Result<Self, String> {
        let display_name = display
            .map(ToString::to_string)
            .or_else(|| std::env::var("DISPLAY").ok())
            .unwrap_or_default();
        if display_name.is_empty() {
            return Err("DISPLAY is not set".into());
        }
        let (conn, screen_num) = RustConnection::connect(Some(display_name.as_str()))
            .map_err(|e| format!("X11 connect('{display_name}') failed: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        let atoms = X11Atoms::intern(&conn)?;
        Ok(Self {
            conn,
            screen_num,
            root,
            atoms,
            display_name,
        })
    }

    /// Queries top-level window IDs via EWMH `_NET_CLIENT_LIST`, falling back to
    /// `QueryTree(root)` when no EWMH window manager is running (e.g. bare `Xvfb`).
    pub fn list_raw_windows(&self) -> Vec<Window> {
        if let Ok(cookie) = self.conn.get_property(
            false,
            self.root,
            self.atoms.net_client_list,
            AtomEnum::WINDOW,
            0,
            4096,
        ) {
            if let Ok(reply) = cookie.reply() {
                if let Some(iter) = reply.value32() {
                    let list: Vec<Window> = iter.collect();
                    if !list.is_empty() {
                        return list;
                    }
                }
            }
        }
        // Fallback for WM-less X11 servers such as bare Xvfb / Xephyr.
        self.conn
            .query_tree(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.children)
            .unwrap_or_default()
    }

    pub fn get_window_title(&self, win: Window) -> String {
        if let Ok(cookie) = self.conn.get_property(
            false,
            win,
            self.atoms.net_wm_name,
            self.atoms.utf8_string,
            0,
            1024,
        ) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    return String::from_utf8_lossy(&reply.value).trim().to_string();
                }
            }
        }
        if let Ok(cookie) = self
            .conn
            .get_property(false, win, self.atoms.wm_name, AtomEnum::ANY, 0, 1024)
        {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    return String::from_utf8_lossy(&reply.value).trim().to_string();
                }
            }
        }
        String::new()
    }

    pub fn get_window_class(&self, win: Window) -> String {
        let Ok(cookie) =
            self.conn
                .get_property(false, win, self.atoms.wm_class, AtomEnum::STRING, 0, 512)
        else {
            return String::new();
        };
        let Ok(reply) = cookie.reply() else {
            return String::new();
        };
        if reply.value.is_empty() {
            return String::new();
        }
        // WM_CLASS is `instance\0class\0`; prefer class name if non-empty.
        let parts: Vec<&str> = reply
            .value
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .filter_map(|s| std::str::from_utf8(s).ok())
            .collect();
        parts
            .get(1)
            .or_else(|| parts.first())
            .copied()
            .unwrap_or("")
            .to_string()
    }

    pub fn get_window_pid(&self, win: Window) -> u32 {
        self.conn
            .get_property(false, win, self.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32()?.next())
            .unwrap_or(0)
    }

    pub fn is_window_minimized(&self, win: Window) -> bool {
        let Ok(cookie) =
            self.conn
                .get_property(false, win, self.atoms.net_wm_state, AtomEnum::ATOM, 0, 64)
        else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        reply
            .value32()
            .is_some_and(|mut atoms| atoms.any(|a| a == self.atoms.net_wm_state_hidden))
    }

    pub fn get_transient_for(&self, win: Window) -> Option<Window> {
        self.conn
            .get_property(
                false,
                win,
                self.atoms.wm_transient_for,
                AtomEnum::WINDOW,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32()?.next())
            .filter(|&w| w != 0)
    }

    pub fn get_window_rect(&self, win: Window) -> Option<RectI32> {
        let geom = self.conn.get_geometry(win).ok()?.reply().ok()?;
        let translated = self
            .conn
            .translate_coordinates(win, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        let left = i32::from(translated.dst_x);
        let top = i32::from(translated.dst_y);
        let w = i32::from(geom.width);
        let h = i32::from(geom.height);
        Some(RectI32::new(left, top, left + w, top + h))
    }

    pub fn get_active_window(&self) -> Option<Window> {
        if let Ok(cookie) = self.conn.get_property(
            false,
            self.root,
            self.atoms.net_active_window,
            AtomEnum::WINDOW,
            0,
            1,
        ) {
            if let Ok(reply) = cookie.reply() {
                if let Some(win) = reply.value32().and_then(|mut it| it.next()) {
                    if win != 0 {
                        return Some(win);
                    }
                }
            }
        }
        self.conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.focus)
            .filter(|&w| w != 0 && w != 1 && w != self.root)
    }

    pub fn query_pointer(&self) -> Option<(PointI32, Option<Window>)> {
        let reply = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        let pt = PointI32::new(i32::from(reply.root_x), i32::from(reply.root_y));
        let child = if reply.child != 0 {
            Some(reply.child)
        } else {
            None
        };
        Some((pt, child))
    }

    pub fn is_window_alive(&self, win: Window) -> bool {
        self.conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
    }

    pub fn window_liveness(&self, win: Window) -> WindowLiveness {
        let Ok(cookie) = self.conn.get_window_attributes(win) else {
            return WindowLiveness::Unknown;
        };
        match cookie.reply() {
            Ok(_) => WindowLiveness::Alive,
            Err(x11rb::errors::ReplyError::X11Error(err))
                if err.error_kind == x11rb::protocol::ErrorKind::Window =>
            {
                WindowLiveness::Closed
            }
            Err(_) => WindowLiveness::Unknown,
        }
    }

    pub fn window_info(
        &self,
        win: Window,
        is_isolated_display: bool,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        let attrs = self.conn.get_window_attributes(win).ok()?.reply().ok()?;
        let rect = self.get_window_rect(win)?;
        let pid = self.get_window_pid(win);
        let start_time = get_process_start_time_100ns(pid);
        let window_id = WindowId::from_native(u64::from(win), pid, start_time);
        let title = self.get_window_title(win);
        let class_name = self.get_window_class(win);
        let app_name = if pid != 0 {
            get_process_name(pid)
        } else if !class_name.is_empty() {
            class_name.to_ascii_lowercase()
        } else {
            format!("x11-{win:x}")
        };
        let visible = attrs.map_state == MapState::VIEWABLE;
        let minimized = self.is_window_minimized(win);
        let owner_agent = owner_lookup(window_id);
        let available_backends = infer_linux_backends(&app_name, is_isolated_display);
        let is_elevated = is_process_elevated(pid);

        Some(WindowInfo {
            canonical_id: window_id.canonical_with_prefix("x11"),
            window_id,
            hwnd: u64::from(win),
            pid,
            process_start_time_100ns: start_time,
            app_name,
            title,
            class_name,
            window_rect: rect,
            client_rect: rect,
            dpi: 96,
            visible,
            minimized,
            owner_agent,
            available_backends,
            is_elevated,
        })
    }

    pub fn enumerate_windows(
        &self,
        include_invisible: bool,
        exclude_ids: &HashSet<u64>,
        is_isolated_display: bool,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Vec<WindowInfo> {
        let mut out = Vec::new();
        for win in self.list_raw_windows() {
            let raw = u64::from(win);
            if exclude_ids.contains(&raw) {
                continue;
            }
            let Some(attrs) = self
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if !include_invisible && attrs.override_redirect {
                continue;
            }
            let Some(info) = self.window_info(win, is_isolated_display, owner_lookup) else {
                continue;
            };
            if info.class_name == "CrunchMouseOverlay" {
                continue;
            }
            if !include_invisible {
                if !info.visible && !info.minimized {
                    continue;
                }
                if info.window_rect.is_empty() && !info.minimized {
                    continue;
                }
            }
            out.push(info);
        }
        out
    }

    pub fn resolve_window_id(
        &self,
        id: WindowId,
        is_isolated_display: bool,
        owner_lookup: &dyn Fn(WindowId) -> Option<String>,
    ) -> Option<WindowInfo> {
        let win = u32::try_from(id.native_id()).ok()?;
        let info = self.window_info(win, is_isolated_display, owner_lookup)?;
        if info.window_id == id {
            Some(info)
        } else {
            None
        }
    }

    pub fn list_monitors(&self) -> Vec<MonitorInfo> {
        let mut monitors = Vec::new();
        if let Ok(res_cookie) = self.conn.randr_get_screen_resources_current(self.root) {
            if let Ok(res) = res_cookie.reply() {
                for (idx, &output) in res.outputs.iter().enumerate() {
                    let Some(out_info) = self
                        .conn
                        .randr_get_output_info(output, res.config_timestamp)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    else {
                        continue;
                    };
                    if out_info.crtc == 0 {
                        continue;
                    }
                    let Some(crtc) = self
                        .conn
                        .randr_get_crtc_info(out_info.crtc, res.config_timestamp)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    else {
                        continue;
                    };
                    if crtc.width == 0 || crtc.height == 0 {
                        continue;
                    }
                    let rect = RectI32::new(
                        i32::from(crtc.x),
                        i32::from(crtc.y),
                        i32::from(crtc.x) + i32::from(crtc.width),
                        i32::from(crtc.y) + i32::from(crtc.height),
                    );
                    let id = String::from_utf8_lossy(&out_info.name).to_string();
                    monitors.push(MonitorInfo {
                        id: if id.is_empty() {
                            format!("X11-OUT-{idx}")
                        } else {
                            id
                        },
                        rect,
                        work_area: rect,
                        dpi_x: 96,
                        dpi_y: 96,
                        is_primary: idx == 0,
                    });
                }
            }
        }
        if monitors.is_empty() {
            let screen = &self.conn.setup().roots[self.screen_num];
            let rect = RectI32::new(
                0,
                0,
                i32::from(screen.width_in_pixels),
                i32::from(screen.height_in_pixels),
            );
            monitors.push(MonitorInfo {
                id: format!("X11-SCREEN-{}", self.screen_num),
                rect,
                work_area: rect,
                dpi_x: 96,
                dpi_y: 96,
                is_primary: true,
            });
        }
        monitors
    }

    pub fn monitor_for_window(&self, window: &WindowInfo) -> Option<MonitorInfo> {
        let monitors = self.list_monitors();
        let cx = window.window_rect.left + window.window_rect.width() / 2;
        let cy = window.window_rect.top + window.window_rect.height() / 2;
        let center = PointI32::new(cx, cy);
        monitors
            .iter()
            .find(|m| m.rect.contains(center))
            .or_else(|| monitors.first())
            .cloned()
    }

    pub fn discover_owned_dialogs(
        &self,
        parent: &WindowInfo,
        policy: DialogInheritancePolicy,
        is_isolated_display: bool,
    ) -> Vec<DialogInfo> {
        let Ok(parent_win) = u32::try_from(parent.native_id()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for win in self.list_raw_windows() {
            if win == parent_win {
                continue;
            }
            let transient = self.get_transient_for(win);
            let owned_by_parent = transient == Some(parent_win);
            if !owned_by_parent {
                continue;
            }
            let Some(info) = self.window_info(win, is_isolated_display, &|_| None) else {
                continue;
            };
            if !info.visible {
                continue;
            }
            let (kind, is_system_dialog) =
                classify_linux_dialog(&info.app_name, &info.title, info.is_elevated);
            let mut dlg = DialogInfo {
                canonical_id: info.canonical_id,
                window_id: info.window_id,
                owner_window_id: Some(parent.window_id),
                pid: info.pid,
                app_name: info.app_name,
                title: info.title,
                class_name: info.class_name,
                kind,
                is_elevated: info.is_elevated,
                is_system_dialog,
                eligible_for_inheritance: false,
                denial_reason: None,
            };
            match validate_dialog_inheritance(policy, parent.window_id, &dlg) {
                Ok(()) => dlg.eligible_for_inheritance = true,
                Err(err) => dlg.denial_reason = Some(err.to_string()),
            }
            out.push(dlg);
        }
        out
    }
}

pub fn infer_linux_backends(app_name: &str, is_isolated_display: bool) -> Vec<BackendKind> {
    let lower = app_name.to_ascii_lowercase();
    let mut backends = Vec::new();
    if is_isolated_display {
        backends.push(BackendKind::VirtualDisplayInput);
    }
    if lower.contains("chrome")
        || lower.contains("chromium")
        || lower.contains("edge")
        || lower.contains("code")
        || lower.contains("electron")
    {
        backends.push(BackendKind::Cdp);
    }
    backends.push(BackendKind::AtSpi2);
    backends.push(BackendKind::AppAdapter);
    backends
}

fn classify_linux_dialog(
    app_name: &str,
    title: &str,
    is_elevated: Option<bool>,
) -> (DialogKind, bool) {
    let lower_app = app_name.to_ascii_lowercase();
    let lower_title = title.to_ascii_lowercase();
    if is_elevated == Some(true)
        || matches!(
            lower_app.as_str(),
            "pkexec"
                | "polkit-gnome-authentication-agent-1"
                | "polkit-kde-authentication-agent-1"
                | "lxpolkit"
                | "gcr-prompter"
                | "sudo"
        )
    {
        return (DialogKind::ElevatedOrSystem, true);
    }
    if lower_title.contains("open")
        || lower_title.contains("save")
        || title.contains("開く")
        || title.contains("保存")
    {
        return (DialogKind::FileDialog, false);
    }
    if lower_title.contains("error")
        || lower_title.contains("warning")
        || title.contains("エラー")
        || title.contains("警告")
    {
        return (DialogKind::ErrorDialog, false);
    }
    if lower_title.contains("confirm") || title.contains("確認") {
        return (DialogKind::ConfirmDialog, false);
    }
    (DialogKind::OwnedWindow, false)
}
