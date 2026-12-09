use std::ffi::c_void;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crunch_mouse_core::{
    compute_image_diff, draw_diff_overlay_rgba, CaptureResult, CaptureStatus, CaptureTarget,
    EngineState, ImageDiffResult, ImageFormat, RectI32, SizeU32, SnapshotMeta, WindowId,
    WindowInfo,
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

#[derive(Debug, Clone)]
pub struct CaptureOptions {
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    /// Encoded image format for VLM optimization (`Png` default or `Jpeg`).
    pub format: ImageFormat,
    /// JPEG quality (`10..=100`, default `80`). Ignored when `format` is `Png`.
    pub quality: u8,
    /// Optional client-relative crop rectangle applied before downscaling.
    pub crop_rect: Option<RectI32>,
    /// When true, highlights changed pixel regions against the previous capture of the same window.
    pub include_diff_overlay: bool,
    /// If true, forces PrintWindow instead of trying WGC first (useful for A/B probing).
    pub force_print_window: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            max_width: None,
            max_height: None,
            format: ImageFormat::Png,
            quality: 80,
            crop_rect: None,
            include_diff_overlay: false,
            force_print_window: false,
        }
    }
}

#[derive(Clone)]
pub(crate) struct RgbaImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Tightly packed RGBA8 pixels (`width * height * 4`).
    pub(crate) data: Vec<u8>,
}

/// Captures a window, client area, sub-rect, UI element, monitor, or full desktop (FR-009).
pub fn capture_target(
    window: Option<&WindowInfo>,
    target: &CaptureTarget,
    options: &CaptureOptions,
) -> CaptureResult {
    init_dpi_awareness();
    match target {
        CaptureTarget::Desktop => capture_desktop(options),
        CaptureTarget::Monitor { monitor_id } => capture_monitor(monitor_id.as_deref(), options),
        CaptureTarget::Window
        | CaptureTarget::Client
        | CaptureTarget::SubRect { .. }
        | CaptureTarget::UiElement { .. } => {
            let Some(win) = window else {
                return CaptureResult::failed(CaptureStatus::WindowNotFound);
            };
            capture_window_target(win, target, options)
        }
    }
}

fn capture_window_target(
    window: &WindowInfo,
    target: &CaptureTarget,
    options: &CaptureOptions,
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

    // Capture full window surface using WGC first (captures occluded DWM windows!),
    // falling back to PrintWindow(PW_RENDERFULLCONTENT).
    let (mut img, method) = if !options.force_print_window {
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

    // Determine desired desktop-absolute crop rect relative to `window.window_rect`.
    let desired_abs_rect = if let Some(crop) = options.crop_rect {
        RectI32::new(
            window.client_rect.left + crop.left,
            window.client_rect.top + crop.top,
            window.client_rect.left + crop.right,
            window.client_rect.top + crop.bottom,
        )
    } else {
        match target {
            CaptureTarget::Window => window.window_rect,
            CaptureTarget::Client => {
                if window.client_rect.is_empty() {
                    window.window_rect
                } else {
                    window.client_rect
                }
            }
            CaptureTarget::SubRect { rect } => {
                // `rect` is in client coordinates when targeting a window.
                RectI32::new(
                    window.client_rect.left + rect.left,
                    window.client_rect.top + rect.top,
                    window.client_rect.left + rect.right,
                    window.client_rect.top + rect.bottom,
                )
            }
            CaptureTarget::UiElement { element_id } => {
                match UiAutomationBackend::get_element_rect(window, element_id) {
                    Ok(r) if !r.is_empty() => r,
                    Ok(_) => {
                        return CaptureResult::failed(CaptureStatus::Unavailable {
                            reason: format!("UI element '{element_id}' has empty bounding rect"),
                        });
                    }
                    Err(e) => {
                        return CaptureResult::failed(CaptureStatus::Unavailable {
                            reason: format!("failed to locate UI element '{element_id}': {e}"),
                        });
                    }
                }
            }
            CaptureTarget::Desktop | CaptureTarget::Monitor { .. } => unreachable!(),
        }
    };

    let capture_rect = if desired_abs_rect != window.window_rect {
        let crop_x = (desired_abs_rect.left - window.window_rect.left).max(0) as u32;
        let crop_y = (desired_abs_rect.top - window.window_rect.top).max(0) as u32;
        let crop_w = desired_abs_rect.width().max(1) as u32;
        let crop_h = desired_abs_rect.height().max(1) as u32;
        if let Some(cropped) = crop_rgba(&img, crop_x, crop_y, crop_w, crop_h) {
            img = cropped;
            RectI32::new(
                window.window_rect.left + crop_x as i32,
                window.window_rect.top + crop_y as i32,
                window.window_rect.left + crop_x as i32 + img.width as i32,
                window.window_rect.top + crop_y as i32 + img.height as i32,
            )
        } else {
            window.window_rect
        }
    } else {
        window.window_rect
    };

    finalize_capture(img, method, window.window_id, window.window_rect, window.client_rect, capture_rect, window.dpi, options)
}

fn capture_desktop(options: &CaptureOptions) -> CaptureResult {
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    let rect = RectI32::new(x, y, x + w, y + h);
    match capture_screen_rect_gdi(rect) {
        Ok(img) => finalize_capture(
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

fn capture_monitor(monitor_id: Option<&str>, options: &CaptureOptions) -> CaptureResult {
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
        Ok(img) => finalize_capture(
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_capture(
    img: RgbaImage,
    method: String,
    window_id: WindowId,
    window_rect: RectI32,
    client_rect: RectI32,
    capture_rect: RectI32,
    dpi: u32,
    options: &CaptureOptions,
) -> CaptureResult {
    let (res, _) = finalize_capture_with_prev(
        img,
        None,
        method,
        window_id,
        window_rect,
        client_rect,
        capture_rect,
        dpi,
        options,
    );
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_capture_with_prev(
    mut img: RgbaImage,
    prev_clean: Option<&RgbaImage>,
    method: String,
    window_id: WindowId,
    window_rect: RectI32,
    client_rect: RectI32,
    capture_rect: RectI32,
    dpi: u32,
    options: &CaptureOptions,
) -> (CaptureResult, RgbaImage) {
    img = maybe_downscale(img, options.max_width, options.max_height);
    let digest = fnv1a_64(&img.data);

    let diff: Option<ImageDiffResult> = prev_clean.and_then(|prev| {
        if prev.width == img.width && prev.height == img.height {
            compute_image_diff(&prev.data, &img.data, img.width, img.height)
        } else {
            None
        }
    });

    let encode_target = if options.include_diff_overlay {
        if let Some(ref d) = diff {
            if !d.changed_regions.is_empty() {
                let mut annotated = img.clone();
                draw_diff_overlay_rgba(
                    &mut annotated.data,
                    annotated.width,
                    annotated.height,
                    &d.changed_regions,
                );
                Some(annotated)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let to_encode = encode_target.as_ref().unwrap_or(&img);
    let encoded = match options.format {
        ImageFormat::Png => encode_png(to_encode),
        ImageFormat::Jpeg => encode_jpeg(to_encode, options.quality),
    };

    let result = match encoded {
        Ok(bytes) => {
            let meta = SnapshotMeta {
                snapshot_id: String::new(), // assigned by EngineState::register_snapshot
                window_id,
                window_rect,
                client_rect,
                capture_rect,
                image_size: SizeU32::new(img.width, img.height),
                dpi,
                generation: 0,
                captured_at_ms: EngineState::now_ms(),
            };
            CaptureResult {
                status: CaptureStatus::Captured { method },
                meta: Some(meta),
                png_bytes: bytes,
                mime_type: options.format.mime_type().to_string(),
                pixel_digest: Some(digest),
                diff,
            }
        }
        Err(reason) => CaptureResult::failed(CaptureStatus::Unavailable {
            reason: format!("{:?} encode failed: {reason}", options.format),
        }),
    };
    (result, img)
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

    let frame_res = rx
        .recv_timeout(Duration::from_millis(800))
        .map_err(|_| "timed out waiting for WGC frame".to_string())?;

    let _ = frame_pool.RemoveFrameArrived(token);
    let _ = session.Close();
    let _ = frame_pool.Close();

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

    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(|e| format!("CreateTexture2D(staging) failed: {e}"))?;
    let staging = staging.ok_or_else(|| "staging texture was None".to_string())?;

    unsafe {
        ctx.CopyResource(&staging, src);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| format!("ID3D11DeviceContext::Map failed: {e}"))?;

    let row_pitch = mapped.RowPitch as usize;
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
        ctx.Unmap(&staging, 0);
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

pub(crate) fn crop_rgba(img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> Option<RgbaImage> {
    if x >= img.width || y >= img.height {
        return None;
    }
    let cw = w.min(img.width - x);
    let ch = h.min(img.height - y);
    if cw == 0 || ch == 0 {
        return None;
    }
    let mut out = vec![0u8; (cw * ch * 4) as usize];
    for row in 0..ch as usize {
        let src_off = ((y as usize + row) * img.width as usize + x as usize) * 4;
        let dst_off = row * cw as usize * 4;
        out[dst_off..dst_off + cw as usize * 4]
            .copy_from_slice(&img.data[src_off..src_off + cw as usize * 4]);
    }
    Some(RgbaImage {
        width: cw,
        height: ch,
        data: out,
    })
}

fn maybe_downscale(img: RgbaImage, max_w: Option<u32>, max_h: Option<u32>) -> RgbaImage {
    let mut scale = 1.0f64;
    if let Some(mw) = max_w {
        if mw > 0 && img.width > mw {
            scale = scale.min(f64::from(mw) / f64::from(img.width));
        }
    }
    if let Some(mh) = max_h {
        if mh > 0 && img.height > mh {
            scale = scale.min(f64::from(mh) / f64::from(img.height));
        }
    }
    if scale >= 1.0 {
        return img;
    }
    let dst_w = ((f64::from(img.width) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(img.height) * scale).round() as u32).max(1);
    let mut out = vec![0u8; (dst_w * dst_h * 4) as usize];
    for dy in 0..dst_h {
        let sy = ((u64::from(dy) * u64::from(img.height)) / u64::from(dst_h)) as usize;
        for dx in 0..dst_w {
            let sx = ((u64::from(dx) * u64::from(img.width)) / u64::from(dst_w)) as usize;
            let si = (sy * img.width as usize + sx) * 4;
            let di = (dy as usize * dst_w as usize + dx as usize) * 4;
            out[di..di + 4].copy_from_slice(&img.data[si..si + 4]);
        }
    }
    RgbaImage {
        width: dst_w,
        height: dst_h,
        data: out,
    }
}

fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, img.width, img.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png write_header: {e}"))?;
        writer
            .write_image_data(&img.data)
            .map_err(|e| format!("png write_image_data: {e}"))?;
    }
    Ok(buf)
}

fn encode_jpeg(img: &RgbaImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut rgb = Vec::with_capacity((img.width * img.height * 3) as usize);
    for px in img.data.as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    let mut buf = Vec::new();
    let encoder = jpeg_encoder::Encoder::new(&mut buf, quality.clamp(10, 100));
    encoder
        .encode(
            &rgb,
            img.width.min(u32::from(u16::MAX)) as u16,
            img.height.min(u32::from(u16::MAX)) as u16,
            jpeg_encoder::ColorType::Rgb,
        )
        .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok(buf)
}

pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    // Sample every 4th byte for large frames to keep hashing sub-millisecond.
    let step = if bytes.len() > 262_144 { 4 } else { 1 };
    let mut i = 0;
    while i < bytes.len() {
        hash ^= u64::from(bytes[i]);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        i += step;
    }
    hash
}
