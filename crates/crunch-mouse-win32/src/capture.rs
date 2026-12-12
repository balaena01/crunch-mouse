use std::ffi::c_void;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crunch_mouse_core::{
    CaptureResult, CaptureStatus, CaptureTarget, RectI32, WindowId, WindowInfo,
};
use crunch_mouse_runtime::{client_bounds, crop_to_bounds, invalid_crop, FrameCache, FrameRequest};
pub use crunch_mouse_runtime::{
    crop_rgba, draw_coordinate_grid_rgba, finalize_capture, finalize_capture_with_prev, fnv1a_64,
    CaptureOptions, RgbaImage,
};
use windows::core::{factory, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};

const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, GetWindowDisplayAffinity, IsIconic, IsWindow, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WDA_EXCLUDEFROMCAPTURE, WDA_MONITOR,
};

use crate::dpi::{init_dpi_awareness, list_monitors};
use crate::uia::UiAutomationBackend;
use crate::window_discovery::u64_to_hwnd;

pub(crate) struct WinRtGuard {
    should_uninit: bool,
}

impl WinRtGuard {
    pub(crate) fn init() -> Result<Self, String> {
        match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => Ok(Self {
                should_uninit: true,
            }),
            Err(e) if e.code() == RPC_E_CHANGED_MODE => Ok(Self {
                should_uninit: false,
            }),
            Err(e) => Err(format!("RoInitialize failed: {e}")),
        }
    }
}

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { RoUninitialize() };
        }
    }
}

/// Captures a window, client area, sub-rect, UI element, monitor, or full desktop (FR-009).
pub fn capture_target(
    window: Option<&WindowInfo>,
    target: &CaptureTarget,
    options: &CaptureOptions,
) -> CaptureResult {
    capture_target_for_delivery(window, target, options, &FrameRequest::full(target))
}

pub(crate) fn capture_target_for_delivery(
    window: Option<&WindowInfo>,
    target: &CaptureTarget,
    options: &CaptureOptions,
    request: &FrameRequest,
) -> CaptureResult {
    init_dpi_awareness();
    match target {
        CaptureTarget::Desktop => capture_desktop(options, request),
        CaptureTarget::Monitor { monitor_id } => {
            capture_monitor(monitor_id.as_deref(), options, request)
        }
        CaptureTarget::Window
        | CaptureTarget::Client
        | CaptureTarget::SubRect { .. }
        | CaptureTarget::UiElement { .. } => {
            let Some(win) = window else {
                return CaptureResult::failed(CaptureStatus::WindowNotFound);
            };
            capture_window_target(win, target, options, request)
        }
    }
}

fn capture_window_target(
    window: &WindowInfo,
    target: &CaptureTarget,
    options: &CaptureOptions,
    request: &FrameRequest,
) -> CaptureResult {
    let hwnd = u64_to_hwnd(window.hwnd);
    if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
        return CaptureResult::failed(CaptureStatus::WindowNotFound);
    }

    // Explicitly report minimized windows instead of silent black frames (FR-009).
    if unsafe { IsIconic(hwnd) }.as_bool() || window.minimized {
        return CaptureResult::failed(CaptureStatus::Minimized);
    }

    // Explicitly detect protected content (DRM / WDA_EXCLUDEFROMCAPTURE).
    let mut affinity = 0u32;
    if unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok()
        && (affinity == WDA_MONITOR.0 || affinity == WDA_EXCLUDEFROMCAPTURE.0)
    {
        return CaptureResult::failed(CaptureStatus::ProtectedContent);
    }

    if window.window_rect.is_empty() {
        return CaptureResult::failed(CaptureStatus::Unavailable {
            reason: "window has zero width or height".into(),
        });
    }

    let Some(desired) = desired_bounds(window, target, options) else {
        return invalid_crop();
    };
    // Capture full window surface using WGC first (captures occluded DWM windows!),
    // falling back to PrintWindow(PW_RENDERFULLCONTENT).
    let (img, method) = if !options.force_print_window {
        match capture_hwnd_wgc(hwnd) {
            Ok((image, driver)) => (image, format!("wgc_{driver}")),
            Err(wgc_err) => match capture_hwnd_print_window(hwnd, window.window_rect) {
                Ok(image) => (
                    image,
                    format!("print_window_fallback (wgc: {wgc_err})"),
                ),
                Err(pw_err) => {
                    return CaptureResult::failed(CaptureStatus::Unavailable {
                        reason: format!("WGC failed ({wgc_err}); PrintWindow failed ({pw_err})"),
                    });
                }
            },
        }
    } else {
        match capture_hwnd_print_window(hwnd, window.window_rect) {
            Ok(image) => (image, "print_window".to_string()),
            Err(err) => {
                return CaptureResult::failed(CaptureStatus::Unavailable {
                    reason: format!("PrintWindow failed: {err}"),
                });
            }
        }
    };

    if matches!(target, CaptureTarget::UiElement { .. })
        && desired_bounds(window, target, options) != Some(desired)
    {
        return invalid_crop();
    }
    let Some(img) = crop_to_bounds(img, window.window_rect, desired) else {
        return invalid_crop();
    };
    FrameCache::default().render(
        request,
        img,
        method,
        window.window_id,
        window.window_rect,
        window.client_rect,
        desired,
        window.dpi,
        options,
    )
}

pub(crate) fn desired_bounds(
    window: &WindowInfo,
    target: &CaptureTarget,
    options: &CaptureOptions,
) -> Option<RectI32> {
    match target {
        CaptureTarget::UiElement { element_id } => {
            let rect = UiAutomationBackend::get_element_rect(window, element_id).ok()?;
            if rect.is_empty() || window.window_rect.intersect(&rect) != Some(rect) {
                return None;
            }
            Some(rect)
        }
        CaptureTarget::SubRect { rect } => client_bounds(window, *rect),
        _ if options.crop_rect.is_some() => client_bounds(window, options.crop_rect.unwrap()),
        CaptureTarget::Client => (!window.client_rect.is_empty()
            && window.window_rect.intersect(&window.client_rect) == Some(window.client_rect))
        .then_some(window.client_rect),
        _ => Some(window.window_rect),
    }
}

fn capture_desktop(options: &CaptureOptions, request: &FrameRequest) -> CaptureResult {
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    let rect = RectI32::new(x, y, x + w, y + h);
    match capture_screen_rect_gdi(rect) {
        Ok(img) => FrameCache::default().render(
            request,
            img,
            "gdi_desktop".into(),
            WindowId::new(0, 0, 0),
            rect,
            rect,
            rect,
            96,
            options,
        ),
        Err(reason) => CaptureResult::failed(CaptureStatus::Unavailable { reason }),
    }
}

fn capture_monitor(
    monitor_id: Option<&str>,
    options: &CaptureOptions,
    request: &FrameRequest,
) -> CaptureResult {
    let monitors = list_monitors();
    let mon = match monitor_id {
        Some(id) => monitors.into_iter().find(|m| m.id == id),
        None => monitors.into_iter().find(|m| m.is_primary),
    };
    let Some(mon) = mon else {
        return CaptureResult::failed(CaptureStatus::Unavailable {
            reason: "requested monitor not found".into(),
        });
    };
    match capture_screen_rect_gdi(mon.rect) {
        Ok(img) => FrameCache::default().render(
            request,
            img,
            "gdi_monitor".into(),
            WindowId::new(0, 0, 0),
            mon.rect,
            mon.rect,
            mon.rect,
            mon.dpi_x,
            options,
        ),
        Err(reason) => CaptureResult::failed(CaptureStatus::Unavailable { reason }),
    }
}

/// Captures a single frame of `hwnd` via Windows Graphics Capture (D3D11 hardware or WARP software).
fn capture_hwnd_wgc(hwnd: HWND) -> Result<(RgbaImage, &'static str), String> {
    let _guard = WinRtGuard::init()?;
    let (d3d_device, d3d_ctx, driver_name) = create_d3d11_device()?;
    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .map_err(|e| format!("cast IDXGIDevice failed: {e}"))?;
    let winrt_inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
        .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?;
    let winrt_device: IDirect3DDevice = winrt_inspectable
        .cast()
        .map_err(|e| format!("cast IDirect3DDevice failed: {e}"))?;

    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| format!("IGraphicsCaptureItemInterop factory failed: {e}"))?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
        .map_err(|e| format!("CreateForWindow failed: {e}"))?;
    let size = item
        .Size()
        .map_err(|e| format!("GraphicsCaptureItem::Size failed: {e}"))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err("WGC item has empty size".into());
    }

    let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        1,
        size,
    )
    .map_err(|e| format!("CreateFreeThreaded failed: {e}"))?;

    let session = frame_pool
        .CreateCaptureSession(&item)
        .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);

    let (tx, rx) = mpsc::channel::<Result<RgbaImage, String>>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let device_clone = d3d_device.clone();
    let ctx_clone = d3d_ctx.clone();

    let token = frame_pool
        .FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, _>::new(
            move |pool, _| {
                if let Some(sender) = tx.lock().ok().and_then(|mut g| g.take()) {
                    let res = (|| -> Result<RgbaImage, String> {
                        let pool = pool
                            .as_ref()
                            .ok_or_else(|| "missing frame pool".to_string())?;
                        let frame = pool
                            .TryGetNextFrame()
                            .map_err(|e| format!("TryGetNextFrame failed: {e}"))?;
                        let surface = frame
                            .Surface()
                            .map_err(|e| format!("frame.Surface failed: {e}"))?;
                        let access: IDirect3DDxgiInterfaceAccess = surface
                            .cast()
                            .map_err(|e| format!("cast IDirect3DDxgiInterfaceAccess failed: {e}"))?;
                        let tex: ID3D11Texture2D = unsafe { access.GetInterface() }
                            .map_err(|e| format!("GetInterface<ID3D11Texture2D> failed: {e}"))?;
                        readback_d3d11_texture(&device_clone, &ctx_clone, &tex)
                    })();
                    let _ = sender.send(res);
                }
                Ok(())
            },
        ))
        .map_err(|e| format!("FrameArrived subscribe failed: {e}"))?;

    session
        .StartCapture()
        .map_err(|e| format!("StartCapture failed: {e}"))?;

    let frame_res = match rx.recv_timeout(Duration::from_millis(800)) {
        Ok(res) => {
            let _ = frame_pool.RemoveFrameArrived(token);
            let _ = session.Close();
            let _ = frame_pool.Close();
            res
        }
        Err(_) => {
            let _ = frame_pool.RemoveFrameArrived(token);
            // Offload stalled headless/WARP WGC teardown so timeout never hangs caller.
            let _ = std::thread::Builder::new()
                .name("crunch-mouse-wgc-oneshot-reap".into())
                .spawn(move || {
                    let _ = session.Close();
                    let _ = frame_pool.Close();
                    drop(item);
                });
            return Err("timed out waiting for WGC frame".to_string());
        }
    };

    frame_res.map(|img| (img, driver_name))
}

pub(crate) fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext, &'static str), String> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_0];
    for (driver, name) in [
        (D3D_DRIVER_TYPE_HARDWARE, "hw"),
        (D3D_DRIVER_TYPE_WARP, "warp"),
    ] {
        let mut device = None;
        let mut ctx = None;
        let res = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
        };
        if res.is_ok() {
            if let (Some(d), Some(c)) = (device, ctx) {
                return Ok((d, c, name));
            }
        }
    }
    Err("D3D11CreateDevice failed for both HARDWARE and WARP".into())
}

pub(crate) fn readback_d3d11_texture(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
) -> Result<RgbaImage, String> {
    readback_with_staging(device, ctx, src, &mut None)
}

/// Each pooled capture session owns one staging texture and one immediate context.
/// The callback serializes both and replaces the texture when the surface changes.
pub(crate) fn readback_with_staging(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    slot: &mut Option<ID3D11Texture2D>,
) -> Result<RgbaImage, String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src.GetDesc(&mut desc) };
    let width = desc.Width;
    let height = desc.Height;
    if width == 0 || height == 0 {
        return Err("captured texture has zero dimensions".into());
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let reusable = slot.as_ref().is_some_and(|tex| {
        let mut current = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut current) };
        current.Width == width
            && current.Height == height
            && current.Format == desc.Format
            && current.SampleDesc.Count == desc.SampleDesc.Count
            && current.SampleDesc.Quality == desc.SampleDesc.Quality
    });
    if !reusable {
        let mut staging = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(|e| format!("CreateTexture2D(staging) failed: {e}"))?;
        *slot = staging;
    }
    let staging = slot
        .as_ref()
        .ok_or_else(|| "staging texture was None".to_string())?;

    unsafe {
        ctx.CopyResource(staging, src);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| format!("ID3D11DeviceContext::Map failed: {e}"))?;

    let row_pitch = mapped.RowPitch as usize;
    if mapped.pData.is_null()
        || row_pitch < width as usize * 4
        || width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .is_none()
    {
        unsafe { ctx.Unmap(staging, 0) };
        return Err("Invalid mapped surface / 読み取り領域が無効です".into());
    }
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let src_base = mapped.pData as *const u8;

    for y in 0..height as usize {
        let src_row = unsafe { std::slice::from_raw_parts(src_base.add(y * row_pitch), (width * 4) as usize) };
        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        for x in 0..width as usize {
            let si = x * 4;
            dst_row[si] = src_row[si + 2]; // R
            dst_row[si + 1] = src_row[si + 1]; // G
            dst_row[si + 2] = src_row[si]; // B
            dst_row[si + 3] = 255; // Opaque window pixel
        }
    }

    unsafe {
        ctx.Unmap(staging, 0);
    }

    Ok(RgbaImage {
        width,
        height,
        data: rgba,
    })
}

/// Captures `hwnd` via `PrintWindow(PW_RENDERFULLCONTENT)` (also works when occluded!).
pub(crate) fn capture_hwnd_print_window(hwnd: HWND, rect: RectI32) -> Result<RgbaImage, String> {
    let width = rect.width().max(1) as u32;
    let height = rect.height().max(1) as u32;
    capture_with_dib(width, height, |mem_dc| {
        let ok = unsafe { PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) };
        if ok.as_bool() {
            Ok(())
        } else {
            Err("PrintWindow returned FALSE".into())
        }
    })
}

fn capture_screen_rect_gdi(rect: RectI32) -> Result<RgbaImage, String> {
    let width = rect.width().max(1) as u32;
    let height = rect.height().max(1) as u32;
    capture_with_dib(width, height, |mem_dc| {
        let screen_dc = unsafe { GetDC(HWND::default()) };
        if screen_dc.0.is_null() {
            return Err("GetDC(NULL) failed".into());
        }
        let res = unsafe {
            BitBlt(
                mem_dc,
                0,
                0,
                width as i32,
                height as i32,
                screen_dc,
                rect.left,
                rect.top,
                SRCCOPY,
            )
        };
        let _ = unsafe { ReleaseDC(HWND::default(), screen_dc) };
        res.map_err(|e| format!("BitBlt failed: {e}"))
    })
}

fn capture_with_dib<F>(width: u32, height: u32, draw: F) -> Result<RgbaImage, String>
where
    F: FnOnce(windows::Win32::Graphics::Gdi::HDC) -> Result<(), String>,
{
    let screen_dc = unsafe { GetDC(HWND::default()) };
    if screen_dc.0.is_null() {
        return Err("GetDC(NULL) failed".into());
    }
    let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
    if mem_dc.0.is_null() {
        let _ = unsafe { ReleaseDC(HWND::default(), screen_dc) };
        return Err("CreateCompatibleDC failed".into());
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits: *mut c_void = std::ptr::null_mut();
    let dib = unsafe { CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
        .map_err(|e| format!("CreateDIBSection failed: {e}"))?;

    let old = unsafe { SelectObject(mem_dc, dib) };
    let draw_res = draw(mem_dc);

    let mut rgba = vec![0u8; (width * height * 4) as usize];
    if draw_res.is_ok() && !bits.is_null() {
        let src = unsafe { std::slice::from_raw_parts(bits as *const u8, rgba.len()) };
        for i in (0..rgba.len()).step_by(4) {
            rgba[i] = src[i + 2];
            rgba[i + 1] = src[i + 1];
            rgba[i + 2] = src[i];
            rgba[i + 3] = 255;
        }
    }

    unsafe {
        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(dib);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
    }

    draw_res?;
    Ok(RgbaImage {
        width,
        height,
        data: rgba,
    })
}
