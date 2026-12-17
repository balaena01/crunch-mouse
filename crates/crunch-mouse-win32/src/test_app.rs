use std::ffi::c_void;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crunch_mouse_core::{PointI32, WindowId, WindowInfo};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, InvalidateRect,
    SetBkMode, SetTextColor, DT_LEFT, DT_WORDBREAK, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassExW,
    SendMessageTimeoutW, SetWindowLongPtrW, SetWindowPos, ShowWindow, ShowWindowAsync,
    TranslateMessage, BS_AUTOCHECKBOX, BS_PUSHBUTTON, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, HWND_TOPMOST, MSG, SMTO_ABORTIFHUNG, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, WM_CLOSE, WM_COMMAND,
    WM_DESTROY, WM_GETTEXT, WM_GETTEXTLENGTH, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_QUIT, WM_RBUTTONUP,
    WM_USER, WNDCLASSEXW, WS_BORDER, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::dpi::init_dpi_awareness;
use crate::window_discovery::{hwnd_to_u64, u64_to_hwnd, window_info_from_hwnd};

const ID_ACTION_BUTTON: usize = 1001;
const ID_CHECK_BUTTON: usize = 1002;
const ID_EDIT_CONTROL: usize = 1003;
const WM_SPAWN_OWNED_DIALOG: u32 = WM_USER + 0x42;
const WM_INPUT_BARRIER: u32 = WM_USER + 0x43;

// Count observations, never key values, coordinates, text or user input outside this test thread.
fn counted_input(message: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_CHAR, WM_MBUTTONDOWN, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_XBUTTONDOWN,
    };
    matches!(
        message,
        WM_LBUTTONDOWN
            | WM_LBUTTONDBLCLK
            | WM_RBUTTONDOWN
            | WM_MBUTTONDOWN
            | WM_XBUTTONDOWN
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
            | WM_KEYDOWN
            | WM_SYSKEYDOWN
            | WM_CHAR
    )
}

#[test]
fn sentinel_counts_input_messages_without_hover_or_barriers() {
    let messages = [
        WM_MOUSEMOVE,
        WM_KEYDOWN,
        WM_MOUSEWHEEL,
        WM_LBUTTONDOWN,
        WM_INPUT_BARRIER,
    ];
    assert_eq!(
        messages.into_iter().filter(|m| counted_input(*m)).count(),
        3
    );
}

type DoneSignal = Arc<(Mutex<bool>, Condvar)>;

fn new_done_signal() -> DoneSignal {
    Arc::new((Mutex::new(false), Condvar::new()))
}

struct SignalOnDrop(DoneSignal);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }
}

fn wait_done(signal: &DoneSignal, timeout: Duration) -> bool {
    let (lock, cvar) = &**signal;
    lock.lock()
        .ok()
        .and_then(|g| cvar.wait_timeout_while(g, timeout, |done| !*done).ok())
        .is_some_and(|(g, _)| *g)
}

fn shutdown_window_thread(
    hwnd: u64,
    thread_id: u32,
    done: &DoneSignal,
    handle: &mut Option<JoinHandle<()>>,
) {
    let _ = unsafe { PostMessageW(u64_to_hwnd(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    if !wait_done(done, Duration::from_millis(1500)) {
        let _ = unsafe { PostMessageW(u64_to_hwnd(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        let _ = wait_done(done, Duration::from_millis(1500));
    }
    if let Some(h) = handle.take() {
        if wait_done(done, Duration::from_millis(50)) {
            let _ = h.join();
        }
    }
}

struct SpawnDialogRequest {
    title: String,
    reply: mpsc::Sender<Result<u64, String>>,
    destroyed: DoneSignal,
}

struct OwnedDialogUserData {
    _signal_on_drop: SignalOnDrop,
}

const ES_MULTILINE_BIT: u32 = 0x0004;
const ES_AUTOVSCROLL_BIT: u32 = 0x0040;
const ES_WANTRETURN_BIT: u32 = 0x1000;
const EM_GETSEL: u32 = 0x00B0;

#[derive(Debug, Clone, Default)]
pub struct TestAppSnapshot {
    pub mouse_moves: u32,
    pub left_clicks: u32,
    pub right_clicks: u32,
    pub double_clicks: u32,
    pub drags: u32,
    pub last_click_client: Option<PointI32>,
    pub scroll_delta_y: i32,
    pub scroll_delta_x: i32,
    pub button_invokes: u32,
    pub check_toggles: u32,
    pub key_downs: Vec<u32>,
    pub edit_text: String,
}

#[derive(Default)]
struct SharedState {
    input_count: u64,
    barrier: u64,
    mouse_moves: u32,
    left_clicks: u32,
    right_clicks: u32,
    double_clicks: u32,
    drags: u32,
    drag_down_pt: Option<PointI32>,
    last_click_client: Option<PointI32>,
    scroll_delta_y: i32,
    scroll_delta_x: i32,
    button_invokes: u32,
    check_toggles: u32,
    key_downs: Vec<u32>,
}

struct WindowUserData {
    state: Arc<Mutex<SharedState>>,
}

/// Self-contained Win32 test window spawned on a background thread (never steals foreground focus).
pub struct TestWin32App {
    hwnd: u64,
    edit_hwnd: u64,
    thread_id: u32,
    state: Arc<Mutex<SharedState>>,
    done: DoneSignal,
    handle: Option<JoinHandle<()>>,
}

impl TestWin32App {
    pub fn spawn(title: &str, x: i32, y: i32, width: i32, height: i32) -> Result<Self, String> {
        Self::spawn_inner(title, x, y, width, height, false, false)
    }

    /// An unassigned, non-activating message sink for a controlled non-interference probe.
    pub fn spawn_input_sentinel() -> Result<Self, String> {
        Self::spawn_inner("Input observer / 入力観測", 0, 0, 400, 300, false, true)
    }

    /// Spawns a non-activating floating (`HWND_TOPMOST`) test window so live visual demos
    /// remain clearly visible even above maximized user windows without stealing focus.
    pub fn spawn_floating(
        title: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<Self, String> {
        Self::spawn_inner(title, x, y, width, height, true, false)
    }

    fn spawn_inner(
        title: &str,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        topmost: bool,
        hidden: bool,
    ) -> Result<Self, String> {
        let title_owned = title.to_string();
        let state = Arc::new(Mutex::new(SharedState::default()));
        let state_thread = Arc::clone(&state);
        let done = new_done_signal();
        let done_thread = Arc::clone(&done);
        let (tx, rx) = mpsc::channel::<Result<(u64, u64, u32), String>>();

        let handle = thread::Builder::new()
            .name("crunch-mouse-test-app".into())
            .spawn(move || {
                let _done_guard = SignalOnDrop(done_thread);
                let tid = unsafe { GetCurrentThreadId() };
                init_dpi_awareness();
                let class_name: Vec<u16> =
                    "CrunchMouseTestAppClass\0".encode_utf16().collect();
                let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
                    lpfnWndProc: Some(test_app_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                unsafe {
                    let _ = RegisterClassExW(&wc);
                }

                let title_w: Vec<u16> = title_owned.encode_utf16().chain(Some(0)).collect();
                let ex_style = if topmost {
                    WS_EX_NOACTIVATE | WS_EX_TOPMOST
                } else {
                    WS_EX_NOACTIVATE
                };
                let hwnd = match unsafe {
                    CreateWindowExW(
                        ex_style,
                        PCWSTR(class_name.as_ptr()),
                        PCWSTR(title_w.as_ptr()),
                        WS_OVERLAPPEDWINDOW,
                        x,
                        y,
                        width,
                        height,
                        HWND::default(),
                        None,
                        hinstance,
                        None,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(format!("CreateWindowExW failed: {e}")));
                        return;
                    }
                };

                // Create standard Win32 child controls for UI Automation & WM_CHAR tests.
                let btn_class: Vec<u16> = "BUTTON\0".encode_utf16().collect();
                let btn_text: Vec<u16> = "Invoke Target\0".encode_utf16().collect();
                let _ = unsafe {
                    CreateWindowExW(
                        Default::default(),
                        PCWSTR(btn_class.as_ptr()),
                        PCWSTR(btn_text.as_ptr()),
                        WS_CHILD
                            | WS_VISIBLE
                            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                                BS_PUSHBUTTON as u32,
                            ),
                        20,
                        20,
                        140,
                        32,
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::HMENU(
                            ID_ACTION_BUTTON as *mut c_void,
                        ),
                        hinstance,
                        None,
                    )
                };

                let chk_text: Vec<u16> = "Check Target\0".encode_utf16().collect();
                let _ = unsafe {
                    CreateWindowExW(
                        Default::default(),
                        PCWSTR(btn_class.as_ptr()),
                        PCWSTR(chk_text.as_ptr()),
                        WS_CHILD
                            | WS_VISIBLE
                            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                                BS_AUTOCHECKBOX as u32,
                            ),
                        180,
                        20,
                        140,
                        32,
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::HMENU(
                            ID_CHECK_BUTTON as *mut c_void,
                        ),
                        hinstance,
                        None,
                    )
                };

                let edit_class: Vec<u16> = "EDIT\0".encode_utf16().collect();
                let edit_hwnd = unsafe {
                    CreateWindowExW(
                        Default::default(),
                        PCWSTR(edit_class.as_ptr()),
                        PCWSTR::null(),
                        WS_CHILD
                            | WS_VISIBLE
                            | WS_BORDER
                            | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                                ES_MULTILINE_BIT | ES_AUTOVSCROLL_BIT | ES_WANTRETURN_BIT,
                            ),
                        20,
                        68,
                        340,
                        80,
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::HMENU(
                            ID_EDIT_CONTROL as *mut c_void,
                        ),
                        hinstance,
                        None,
                    )
                }
                .unwrap_or_default();

                let user_data = Box::new(WindowUserData {
                    state: Arc::clone(&state_thread),
                });
                let user_ptr = Box::into_raw(user_data);
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, user_ptr as isize);
                    if topmost {
                        let _ = SetWindowPos(
                            hwnd,
                            HWND_TOPMOST,
                            x,
                            y,
                            width,
                            height,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                    } else if !hidden {
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                }

                let _ = tx.send(Ok((hwnd_to_u64(hwnd), hwnd_to_u64(edit_hwnd), tid)));

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.as_bool() {
                    if hidden {
                        if msg.message == WM_INPUT_BARRIER {
                            state_thread.lock().unwrap().barrier += 1;
                            continue;
                        }
                        if counted_input(msg.message) {
                            state_thread.lock().unwrap().input_count += 1;
                            continue;
                        }
                    }
                    let _ = unsafe { TranslateMessage(&msg) };
                    unsafe { DispatchMessageW(&msg) };
                }

                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(user_ptr));
                }
            })
            .map_err(|e| format!("failed to spawn test app thread: {e}"))?;

        let (hwnd, edit_hwnd, thread_id) = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "timed out waiting for test app window creation".to_string())??;

        // Give DWM a brief moment to compose the window surface.
        thread::sleep(Duration::from_millis(60));

        Ok(Self {
            hwnd,
            edit_hwnd,
            thread_id,
            state,
            done,
            handle: Some(handle),
        })
    }

    pub fn hwnd(&self) -> u64 {
        self.hwnd
    }

    pub fn window_info(&self) -> Option<WindowInfo> {
        window_info_from_hwnd(u64_to_hwnd(self.hwnd), &|_| None)
    }

    pub fn window_id(&self) -> Option<WindowId> {
        self.window_info().map(|w| w.window_id)
    }

    pub fn edit_text(&self) -> String {
        let eh = u64_to_hwnd(self.edit_hwnd);
        if eh.0.is_null() {
            return String::new();
        }
        let mut len_res = 0usize;
        let ok_len = unsafe {
            SendMessageTimeoutW(
                eh,
                WM_GETTEXTLENGTH,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                500,
                Some(&mut len_res),
            )
        };
        if ok_len.0 == 0 || len_res == 0 {
            return String::new();
        }
        let cap = len_res.min(65_535) + 1;
        let mut buf = vec![0u16; cap];
        let mut copied = 0usize;
        let ok_txt = unsafe {
            SendMessageTimeoutW(
                eh,
                WM_GETTEXT,
                WPARAM(buf.len()),
                LPARAM(buf.as_mut_ptr() as isize),
                SMTO_ABORTIFHUNG,
                500,
                Some(&mut copied),
            )
        };
        if ok_txt.0 == 0 || copied == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..copied.min(buf.len())])
    }

    /// Returns the current `(start, end)` UTF-16 character selection range of the Edit control (`EM_GETSEL`).
    pub fn edit_selection(&self) -> (u32, u32) {
        let eh = u64_to_hwnd(self.edit_hwnd);
        if eh.0.is_null() {
            return (0, 0);
        }
        let mut start = 0u32;
        let mut end = 0u32;
        let mut res = 0usize;
        let _ = unsafe {
            SendMessageTimeoutW(
                eh,
                EM_GETSEL,
                WPARAM((&mut start as *mut u32) as usize),
                LPARAM((&mut end as *mut u32) as isize),
                SMTO_ABORTIFHUNG,
                200,
                Some(&mut res),
            )
        };
        (start, end)
    }

    pub fn observed_input_count(&self) -> Option<u64> {
        let before = self.state.lock().ok()?.barrier;
        unsafe {
            PostMessageW(
                u64_to_hwnd(self.hwnd),
                WM_INPUT_BARRIER,
                WPARAM(0),
                LPARAM(0),
            )
        }
        .ok()?;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(200) {
            let state = self.state.lock().ok()?;
            if state.barrier != before {
                return Some(state.input_count);
            }
            drop(state);
            thread::sleep(Duration::from_millis(2));
        }
        None
    }

    pub fn snapshot(&self) -> TestAppSnapshot {
        let guard = self.state.lock().unwrap();
        TestAppSnapshot {
            mouse_moves: guard.mouse_moves,
            left_clicks: guard.left_clicks,
            right_clicks: guard.right_clicks,
            double_clicks: guard.double_clicks,
            drags: guard.drags,
            last_click_client: guard.last_click_client,
            scroll_delta_y: guard.scroll_delta_y,
            scroll_delta_x: guard.scroll_delta_x,
            button_invokes: guard.button_invokes,
            check_toggles: guard.check_toggles,
            key_downs: guard.key_downs.clone(),
            edit_text: self.edit_text(),
        }
    }

    pub fn move_and_resize(&self, x: i32, y: i32, w: i32, h: i32) {
        let _ = unsafe {
            SetWindowPos(
                u64_to_hwnd(self.hwnd),
                HWND::default(),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS,
            )
        };
        thread::sleep(Duration::from_millis(60));
    }

    pub fn minimize(&self) {
        let _ = unsafe { ShowWindowAsync(u64_to_hwnd(self.hwnd), SW_SHOWMINNOACTIVE) };
        thread::sleep(Duration::from_millis(80));
    }

    pub fn restore_noactivate(&self) {
        let _ = unsafe { ShowWindowAsync(u64_to_hwnd(self.hwnd), SW_SHOWNOACTIVATE) };
        thread::sleep(Duration::from_millis(80));
    }

    /// Closes this test window immediately (simulates target window terminating mid-operation, FR-019).
    pub fn close_now(&mut self) {
        shutdown_window_thread(self.hwnd, self.thread_id, &self.done, &mut self.handle);
    }

    /// Spawns a non-activating popup dialog owned by this window (`GW_OWNER = self.hwnd`, FR-015)
    /// on the same Win32 UI thread to avoid cross-thread `AttachThreadInput` deadlocks.
    pub fn spawn_owned_dialog(&self, title: &str) -> Result<TestOwnedDialog, String> {
        let (tx, rx) = mpsc::channel::<Result<u64, String>>();
        let destroyed = new_done_signal();
        let req = Box::new(SpawnDialogRequest {
            title: title.to_string(),
            reply: tx,
            destroyed: Arc::clone(&destroyed),
        });
        let req_ptr = Box::into_raw(req);
        let posted = unsafe {
            PostMessageW(
                u64_to_hwnd(self.hwnd),
                WM_SPAWN_OWNED_DIALOG,
                WPARAM(0),
                LPARAM(req_ptr as isize),
            )
        };
        if let Err(e) = posted {
            unsafe {
                drop(Box::from_raw(req_ptr));
            }
            return Err(format!("PostMessageW(WM_SPAWN_OWNED_DIALOG) failed: {e}"));
        }
        let hwnd = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "timed out waiting for same-thread owned dialog".to_string())??;
        thread::sleep(Duration::from_millis(40));
        Ok(TestOwnedDialog {
            hwnd,
            thread_id: 0,
            done: destroyed,
            handle: None,
        })
    }
}

impl Drop for TestWin32App {
    fn drop(&mut self) {
        shutdown_window_thread(self.hwnd, self.thread_id, &self.done, &mut self.handle);
    }
}

unsafe extern "system" fn test_app_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowUserData;
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut client = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
            // Distinct blue-slate background + vivid orange target canvas so capture is unambiguously non-black.
            let bg_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x00443322));
            let _ = FillRect(hdc, &client, bg_brush);
            let _ = DeleteObject(bg_brush);

            let canvas_rect = RECT {
                left: 20,
                top: 165,
                right: (client.right - 20).max(40),
                bottom: (client.bottom - 20).max(185),
            };
            let canvas_brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x002288EE));
            let _ = FillRect(hdc, &canvas_rect, canvas_brush);
            let _ = DeleteObject(canvas_brush);

            if !ptr.is_null() {
                if let Ok(st) = (*ptr).state.lock() {
                    if let Some(pt) = st.last_click_client {
                        if pt.x >= canvas_rect.left
                            && pt.x < canvas_rect.right
                            && pt.y >= canvas_rect.top
                            && pt.y < canvas_rect.bottom
                        {
                            let dot = RECT {
                                left: pt.x - 5,
                                top: pt.y - 5,
                                right: pt.x + 5,
                                bottom: pt.y + 5,
                            };
                            let dot_brush =
                                CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x00FFFFFF));
                            let _ = FillRect(hdc, &dot, dot_brush);
                            let _ = DeleteObject(dot_brush);
                        }
                    }

                    let summary = format!(
                        "Canvas | Clicks: {}  Drags: {}  Scroll: ({}, {})\nUIA Button: {}  Check: {}  Moves: {}",
                        st.left_clicks + st.right_clicks,
                        st.drags,
                        st.scroll_delta_x,
                        st.scroll_delta_y,
                        st.button_invokes,
                        st.check_toggles,
                        st.mouse_moves
                    );
                    let mut text_w: Vec<u16> = summary.encode_utf16().collect();
                    let mut text_rect = RECT {
                        left: canvas_rect.left + 8,
                        top: canvas_rect.top + 8,
                        right: canvas_rect.right - 8,
                        bottom: canvas_rect.bottom - 8,
                    };
                    let _ = SetBkMode(hdc, TRANSPARENT);
                    let _ = SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x00FFFFFF));
                    let _ = DrawTextW(hdc, &mut text_w, &mut text_rect, DT_LEFT | DT_WORDBREAK);
                }
            }

            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            if !ptr.is_null() {
                if let Ok(mut st) = (*ptr).state.lock() {
                    st.mouse_moves += 1;
                }
            }
        }
        WM_LBUTTONDOWN => {
            if !ptr.is_null() {
                let x = (lparam.0 & 0xffff) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
                if let Ok(mut st) = (*ptr).state.lock() {
                    st.drag_down_pt = Some(PointI32::new(x, y));
                }
            }
        }
        WM_LBUTTONUP => {
            if !ptr.is_null() {
                let x = (lparam.0 & 0xffff) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
                if let Ok(mut st) = (*ptr).state.lock() {
                    if let Some(down) = st.drag_down_pt.take() {
                        let dist = (x - down.x).abs() + (y - down.y).abs();
                        if dist >= 10 {
                            st.drags += 1;
                        } else {
                            st.left_clicks += 1;
                        }
                    } else {
                        st.left_clicks += 1;
                    }
                    st.last_click_client = Some(PointI32::new(x, y));
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        WM_RBUTTONUP => {
            if !ptr.is_null() {
                let x = (lparam.0 & 0xffff) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
                if let Ok(mut st) = (*ptr).state.lock() {
                    st.right_clicks += 1;
                    st.last_click_client = Some(PointI32::new(x, y));
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        WM_LBUTTONDBLCLK => {
            if !ptr.is_null() {
                if let Ok(mut st) = (*ptr).state.lock() {
                    st.double_clicks += 1;
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        WM_MOUSEWHEEL => {
            if !ptr.is_null() {
                let delta = ((wparam.0 >> 16) & 0xffff) as i16 as i32;
                if let Ok(mut st) = (*ptr).state.lock() {
                    st.scroll_delta_y += delta;
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        WM_MOUSEHWHEEL => {
            if !ptr.is_null() {
                let delta = ((wparam.0 >> 16) & 0xffff) as i16 as i32;
                if let Ok(mut st) = (*ptr).state.lock() {
                    st.scroll_delta_x += delta;
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        WM_KEYDOWN => {
            if !ptr.is_null() {
                if let Ok(mut st) = (*ptr).state.lock() {
                    st.key_downs.push(wparam.0 as u32);
                }
            }
        }
        WM_COMMAND => {
            if !ptr.is_null() {
                let ctrl_id = wparam.0 & 0xffff;
                if let Ok(mut st) = (*ptr).state.lock() {
                    let notification = wparam.0 >> 16;
                    if (matches!(ctrl_id, ID_ACTION_BUTTON | ID_CHECK_BUTTON) && notification == 0)
                        || (ctrl_id == ID_EDIT_CONTROL && notification == 0x0300)
                    {
                        st.input_count += 1;
                    }
                    if ctrl_id == ID_ACTION_BUTTON {
                        st.button_invokes += 1;
                    } else if ctrl_id == ID_CHECK_BUTTON {
                        st.check_toggles += 1;
                    }
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
        WM_SPAWN_OWNED_DIALOG => {
            if lparam.0 != 0 {
                let req = Box::from_raw(lparam.0 as *mut SpawnDialogRequest);
                let res = create_same_thread_owned_dialog(hwnd, &req.title, req.destroyed);
                let _ = req.reply.send(res);
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Topmost non-activating occluder window owned by our test process (verifies occluded capture & cursor hiding).
pub struct TestOccluderWindow {
    hwnd: u64,
    thread_id: u32,
    done: DoneSignal,
    handle: Option<JoinHandle<()>>,
}

impl TestOccluderWindow {
    pub fn spawn(x: i32, y: i32, width: i32, height: i32) -> Result<Self, String> {
        let done = new_done_signal();
        let done_thread = Arc::clone(&done);
        let (tx, rx) = mpsc::channel::<Result<(u64, u32), String>>();
        let handle = thread::Builder::new()
            .name("crunch-mouse-test-occluder".into())
            .spawn(move || {
                let _done_guard = SignalOnDrop(done_thread);
                let tid = unsafe { GetCurrentThreadId() };
                init_dpi_awareness();
                let class_name: Vec<u16> =
                    "CrunchMouseTestOccluderClass\0".encode_utf16().collect();
                let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(occluder_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                unsafe {
                    let _ = RegisterClassExW(&wc);
                }
                let title_w: Vec<u16> = "crunch-mouse Occluder\0".encode_utf16().collect();
                let hwnd = match unsafe {
                    CreateWindowExW(
                        WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                        PCWSTR(class_name.as_ptr()),
                        PCWSTR(title_w.as_ptr()),
                        WS_OVERLAPPEDWINDOW,
                        x,
                        y,
                        width,
                        height,
                        HWND::default(),
                        None,
                        hinstance,
                        None,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(format!("CreateWindowExW occluder failed: {e}")));
                        return;
                    }
                };
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        x,
                        y,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                let _ = tx.send(Ok((hwnd_to_u64(hwnd), tid)));

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.as_bool() {
                    let _ = unsafe { TranslateMessage(&msg) };
                    unsafe { DispatchMessageW(&msg) };
                }
            })
            .map_err(|e| format!("failed to spawn occluder thread: {e}"))?;

        let (hwnd, thread_id) = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "timed out waiting for occluder window".to_string())??;
        thread::sleep(Duration::from_millis(50));
        Ok(Self {
            hwnd,
            thread_id,
            done,
            handle: Some(handle),
        })
    }

    pub fn hwnd(&self) -> u64 {
        self.hwnd
    }
}

impl Drop for TestOccluderWindow {
    fn drop(&mut self) {
        shutdown_window_thread(self.hwnd, self.thread_id, &self.done, &mut self.handle);
    }
}

unsafe fn create_same_thread_owned_dialog(
    owner_hwnd: HWND,
    title: &str,
    destroyed: DoneSignal,
) -> Result<u64, String> {
    let class_name: Vec<u16> = "CrunchMouseSameThreadDialogClass\0"
        .encode_utf16()
        .collect();
    let hinstance = GetModuleHandleW(None).unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(owned_dialog_wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    let _ = RegisterClassExW(&wc);

    let title_w: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    let hwnd = CreateWindowExW(
        WS_EX_NOACTIVATE,
        PCWSTR(class_name.as_ptr()),
        PCWSTR(title_w.as_ptr()),
        WS_OVERLAPPEDWINDOW,
        220,
        220,
        300,
        180,
        owner_hwnd,
        None,
        hinstance,
        None,
    )
    .map_err(|e| format!("CreateWindowExW same-thread dialog failed: {e}"))?;

    let data = Box::new(OwnedDialogUserData {
        _signal_on_drop: SignalOnDrop(destroyed),
    });
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(data) as isize);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    Ok(hwnd_to_u64(hwnd))
}

unsafe extern "system" fn owned_dialog_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut client = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
            let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0011AA33));
            let _ = FillRect(hdc, &client, brush);
            let _ = DeleteObject(brush);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OwnedDialogUserData;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn occluder_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut client = RECT::default();
            let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
            let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0011AA33));
            let _ = FillRect(hdc, &client, brush);
            let _ = DeleteObject(brush);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Non-activating popup dialog owned by a parent `TestWin32App` window (tests FR-015 dialog tracking).
pub struct TestOwnedDialog {
    hwnd: u64,
    thread_id: u32,
    done: DoneSignal,
    handle: Option<JoinHandle<()>>,
}

impl TestOwnedDialog {
    pub fn spawn(owner_hwnd: u64, title: &str) -> Result<Self, String> {
        let title_owned = title.to_string();
        let done = new_done_signal();
        let done_thread = Arc::clone(&done);
        let (tx, rx) = mpsc::channel::<Result<(u64, u32), String>>();
        let handle = thread::Builder::new()
            .name("crunch-mouse-test-dialog".into())
            .spawn(move || {
                let _done_guard = SignalOnDrop(done_thread);
                let tid = unsafe { GetCurrentThreadId() };
                init_dpi_awareness();
                let class_name: Vec<u16> =
                    "CrunchMouseTestDialogClass\0".encode_utf16().collect();
                let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(occluder_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                unsafe {
                    let _ = RegisterClassExW(&wc);
                }
                let title_w: Vec<u16> = title_owned.encode_utf16().chain(Some(0)).collect();
                let hwnd = match unsafe {
                    CreateWindowExW(
                        WS_EX_NOACTIVATE,
                        PCWSTR(class_name.as_ptr()),
                        PCWSTR(title_w.as_ptr()),
                        WS_OVERLAPPEDWINDOW,
                        220,
                        220,
                        300,
                        180,
                        u64_to_hwnd(owner_hwnd),
                        None,
                        hinstance,
                        None,
                    )
                } {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(format!("CreateWindowExW dialog failed: {e}")));
                        return;
                    }
                };
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
                let _ = tx.send(Ok((hwnd_to_u64(hwnd), tid)));

                let mut msg = MSG::default();
                while unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) }.as_bool() {
                    let _ = unsafe { TranslateMessage(&msg) };
                    unsafe { DispatchMessageW(&msg) };
                }
            })
            .map_err(|e| format!("failed to spawn dialog thread: {e}"))?;

        let (hwnd, thread_id) = rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "timed out waiting for owned dialog".to_string())??;
        thread::sleep(Duration::from_millis(50));
        Ok(Self {
            hwnd,
            thread_id,
            done,
            handle: Some(handle),
        })
    }

    pub fn hwnd(&self) -> u64 {
        self.hwnd
    }

    pub fn window_info(&self) -> Option<WindowInfo> {
        window_info_from_hwnd(u64_to_hwnd(self.hwnd), &|_| None)
    }

    pub fn window_id(&self) -> Option<WindowId> {
        self.window_info().map(|w| w.window_id)
    }
}

impl Drop for TestOwnedDialog {
    fn drop(&mut self) {
        if self.handle.is_some() {
            shutdown_window_thread(self.hwnd, self.thread_id, &self.done, &mut self.handle);
        } else {
            let _ = unsafe { PostMessageW(u64_to_hwnd(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            let _ = wait_done(&self.done, Duration::from_millis(1500));
        }
    }
}
