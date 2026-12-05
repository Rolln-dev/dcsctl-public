//! Windows Graphics Capture (WGC) window capture and WIC PNG encoding.
//!
//! Captures a process's main window directly via `GraphicsCaptureItem` and a
//! free-threaded `Direct3D11CaptureFramePool`, so capture works even when other
//! windows overlap the target. Minimized windows have no surface content and
//! are refused unless `restore` is requested.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{Interface, Result as WinResult, HSTRING};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, DXGI_ERROR_WAIT_TIMEOUT};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, SetForegroundWindow, ShowWindowAsync, SW_SHOWNOACTIVATE,
};

/// `VK_MENU` (Alt): synthesized around `SetForegroundWindow` to pass Windows' foreground lock.
const VK_MENU_BYTE: u8 = 0x12;

/// One captured BGRA frame from WGC.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Tightly packed 32bpp BGRA pixel data (`width * height * 4` bytes).
    pub bgra: Vec<u8>,
    /// `Direct3D11CaptureFrame::SystemRelativeTime` in 100-ns ticks.
    pub system_relative_time_100ns: i64,
    /// True if the window's content size changed on this frame and the pool was recreated.
    pub resized: bool,
}

/// Result of a WGC screenshot capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WgcScreenshotResult {
    /// Captured image width in pixels.
    pub width: u32,
    /// Captured image height in pixels.
    pub height: u32,
    /// Whether the target window was the foreground window at capture time.
    pub foreground: bool,
}

/// RAII guard for WinRT MTA + COM MTA initialization on the current thread.
pub struct ComGuard {
    ro_init: bool,
    co_init: bool,
}

impl ComGuard {
    /// Initialize WinRT and COM as multithreaded on the current thread.
    pub fn new() -> Result<Self, String> {
        let ro_init = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => true,
            // RPC_E_CHANGED_MODE (0x80010106): thread already initialized as STA (e.g. test runner).
            Err(e) if e.code().0 as u32 == 0x8001_0106 => false,
            Err(e) => return Err(format!("RoInitialize failed: {e}")),
        };
        let co_init = match unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            Ok(()) => true,
            Err(e) if e.code().0 as u32 == 0x8001_0106 => false,
            Err(e) => {
                if ro_init {
                    unsafe { RoUninitialize() };
                }
                return Err(format!("CoInitializeEx failed: {e}"));
            }
        };
        Ok(Self { ro_init, co_init })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.co_init {
            unsafe { CoUninitialize() };
        }
        if self.ro_init {
            unsafe { RoUninitialize() };
        }
    }
}

/// Find the main window (`HWND`) for `pid`.
///
/// Prefers visible non-iconic windows; if only a minimized window exists,
/// returns it so the caller can either refuse or restore it when `restore` is set.
pub fn find_main_window_for_pid(pid: u32) -> Result<HWND, String> {
    struct Search {
        pid: u32,
        visible: Option<HWND>,
        iconic: Option<HWND>,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let state = &mut *(lparam.0 as *mut Search);
        let mut win_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
        if win_pid == state.pid && IsWindowVisible(hwnd).as_bool() {
            if IsIconic(hwnd).as_bool() {
                if state.iconic.is_none() {
                    state.iconic = Some(hwnd);
                }
            } else {
                let mut rect = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rect);
                if rect.right > rect.left && rect.bottom > rect.top {
                    state.visible = Some(hwnd);
                    return windows::core::BOOL(0);
                }
            }
        }
        windows::core::BOOL(1)
    }
    let mut search = Search {
        pid,
        visible: None,
        iconic: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut search as *mut Search as isize));
    }
    search.visible.or(search.iconic).ok_or_else(|| {
        let desktop = current_desktop_name().unwrap_or_else(|| "unknown".to_owned());
        let hint = if desktop.eq_ignore_ascii_case("Default") {
            String::new()
        } else {
            "; window capture must run on the interactive desktop (Default), not an isolated \
             agent desktop such as Antigravity's"
                .to_owned()
        };
        format!(
            "Selected process (PID {pid}) has no visible top-level window on this desktop \
             ({desktop}){hint}"
        )
    })
}

/// Name of the desktop the calling thread runs on (`Default` for the
/// interactive desktop), or `None` when it cannot be read.
pub fn current_desktop_name() -> Option<String> {
    use windows::Win32::System::StationsAndDesktops::{
        GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;
    let desk = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    }
    .ok()?;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Prepare `hwnd` for WGC capture: refuse minimized unless `restore`, and
/// optionally bring to foreground when `focus` is true.
pub fn prepare_window(hwnd: HWND, focus: bool, restore: bool) -> Result<(), String> {
    if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return Err("Selected process window no longer exists".to_owned());
    }
    if unsafe { IsIconic(hwnd).as_bool() } {
        if !focus && !restore {
            return Err(
                "DCS window is minimized and cannot be captured (restore it or pass --restore)"
                    .to_owned(),
            );
        }
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
        }
        let deadline = Instant::now() + Duration::from_millis(800);
        while unsafe { IsIconic(hwnd).as_bool() } && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        if unsafe { IsIconic(hwnd).as_bool() } {
            return Err("DCS window remained minimized after restore".to_owned());
        }
    }
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return Err("DCS window is not visible".to_owned());
    }
    if focus && unsafe { GetForegroundWindow() } != hwnd {
        unsafe {
            keybd_event(VK_MENU_BYTE, 0, KEYBD_EVENT_FLAGS(0), 0);
            let _ = SetForegroundWindow(hwnd);
            keybd_event(VK_MENU_BYTE, 0, KEYEVENTF_KEYUP, 0);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Return true if `hwnd` is currently the foreground window.
pub fn is_window_foreground(hwnd: HWND) -> bool {
    unsafe { GetForegroundWindow() == hwnd }
}

/// Create a D3D11 device with BGRA support and its WinRT `IDirect3DDevice` wrapper.
pub fn create_d3d11() -> WinResult<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device = device.ok_or_else(|| {
        windows::core::Error::new(
            windows::core::HRESULT(-1),
            "D3D11CreateDevice returned no device",
        )
    })?;
    let context = context.ok_or_else(|| {
        windows::core::Error::new(
            windows::core::HRESULT(-1),
            "D3D11CreateDevice returned no context",
        )
    })?;
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
    let d3d_device: IDirect3DDevice = inspectable.cast()?;
    Ok((device, context, d3d_device))
}

/// Active Windows.Graphics.Capture session on a single `HWND`.
pub struct WgcSession {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    d3d_device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    frame_token: Option<i64>,
    closed_token: Option<i64>,
    item: GraphicsCaptureItem,
    latest: Arc<(Mutex<u64>, Condvar)>,
    item_closed: Arc<AtomicBool>,
}

impl WgcSession {
    /// Start a free-threaded WGC session capturing `hwnd`.
    pub fn start(hwnd: HWND) -> Result<Self, String> {
        let (device, context, d3d_device) =
            create_d3d11().map_err(|e| format!("D3D11 init failed: {e}"))?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| format!("WGC interop factory failed: {e}"))?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|e| format!("CreateForWindow failed: {e}"))?;
        let size = item
            .Size()
            .map_err(|e| format!("GraphicsCaptureItem::Size failed: {e}"))?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(format!(
                "window has empty capture size ({}x{})",
                size.Width, size.Height
            ));
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| format!("CreateFreeThreaded failed: {e}"))?;

        let latest = Arc::new((Mutex::new(0u64), Condvar::new()));
        let latest_cb = Arc::clone(&latest);
        let frame_token = pool
            .FrameArrived(&TypedEventHandler::new(move |_, _| {
                let (lock, cvar) = &*latest_cb;
                let mut seq = lock.lock().unwrap();
                *seq += 1;
                cvar.notify_all();
                Ok(())
            }))
            .map_err(|e| format!("FrameArrived subscribe failed: {e}"))?;

        let item_closed = Arc::new(AtomicBool::new(false));
        let closed_flag = Arc::clone(&item_closed);
        let closed_latest = Arc::clone(&latest);
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                closed_flag.store(true, Ordering::SeqCst);
                let (lock, cvar) = &*closed_latest;
                let _guard = lock.lock().unwrap();
                cvar.notify_all();
                Ok(())
            }))
            .ok();

        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;
        let _ = session.SetIsCursorCaptureEnabled(false);

        // Best-effort borderless capture (with bounded wait on RequestAccessAsync).
        if let Ok(op) =
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while op.Status().map(|s| s.0 == 0).unwrap_or(false) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if op.Status().map(|s| s.0 == 0).unwrap_or(false) {
                let _ = op.Cancel();
            } else {
                let _ = op.GetResults();
            }
        }
        let _ = session.SetIsBorderRequired(false);

        session
            .StartCapture()
            .map_err(|e| format!("StartCapture failed: {e}"))?;

        Ok(Self {
            device,
            context,
            d3d_device,
            pool,
            session,
            pool_size: size,
            staging: None,
            frame_token: Some(frame_token),
            closed_token,
            item,
            latest,
            item_closed,
        })
    }

    /// Return true if the captured window has been closed.
    pub fn is_closed(&self) -> bool {
        self.item_closed.load(Ordering::SeqCst)
    }

    /// Current frame arrival sequence number.
    pub fn sequence(&self) -> u64 {
        *self.latest.0.lock().unwrap()
    }

    /// Access the underlying D3D11 device (for Media Foundation DXGI device manager).
    pub fn d3d11_device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Wait up to `timeout` for the next frame newer than `after_seq` (or any
    /// queued frame if `after_seq` is `None`).
    pub fn grab_next_frame(
        &mut self,
        after_seq: Option<u64>,
        timeout: Duration,
    ) -> Result<CapturedFrame, String> {
        let deadline = Instant::now() + timeout;
        let start_seq = after_seq.unwrap_or_else(|| self.sequence());
        loop {
            if self.is_closed() {
                return Err("captured window was closed".to_owned());
            }
            if let Some(frame) = self.try_grab_latest_frame()? {
                return Ok(frame);
            }
            let (lock, cvar) = &*self.latest;
            let seq = lock.lock().unwrap();
            if *seq > start_seq {
                drop(seq);
                if let Some(frame) = self.try_grab_latest_frame()? {
                    return Ok(frame);
                }
                continue;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(format!(
                    "WGC frame timed out after {:.1}s ({})",
                    timeout.as_secs_f64(),
                    DXGI_ERROR_WAIT_TIMEOUT.0
                ));
            }
            let (_guard, wait_res) = cvar.wait_timeout(seq, rem).unwrap();
            if wait_res.timed_out() && Instant::now() >= deadline {
                return Err(format!(
                    "WGC frame timed out after {:.1}s",
                    timeout.as_secs_f64()
                ));
            }
        }
    }

    /// Drain any queued frames from the pool and copy only the newest one to CPU memory.
    ///
    /// Releases each `Direct3D11CaptureFrame` promptly so the 2-buffer pool never stalls.
    pub fn try_grab_latest_frame(&mut self) -> Result<Option<CapturedFrame>, String> {
        let mut newest = None;
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            // Drop any older queued frame immediately before taking the next one.
            newest = Some(frame);
        }
        let Some(frame) = newest else {
            return Ok(None);
        };

        let content_size = frame
            .ContentSize()
            .map_err(|e| format!("ContentSize failed: {e}"))?;
        let rel_time = frame.SystemRelativeTime().map(|t| t.Duration).unwrap_or(0);
        let resized = content_size.Width != self.pool_size.Width
            || content_size.Height != self.pool_size.Height;

        if content_size.Width <= 0 || content_size.Height <= 0 {
            drop(frame);
            return Err("captured window shrank to empty size".to_owned());
        }

        let surface = frame
            .Surface()
            .map_err(|e| format!("frame.Surface failed: {e}"))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| format!("IDirect3DDxgiInterfaceAccess cast failed: {e}"))?;
        let tex: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| format!("GetInterface<ID3D11Texture2D> failed: {e}"))?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let width = (content_size.Width as u32).min(desc.Width);
        let height = (content_size.Height as u32).min(desc.Height);

        let need_new_staging = match &self.staging {
            Some((sw, sh, _)) => *sw != desc.Width || *sh != desc.Height,
            None => true,
        };
        if need_new_staging {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: desc.SampleDesc,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
            }
            if let Some(st) = staging {
                self.staging = Some((desc.Width, desc.Height, st));
            }
        }
        let staging = &self
            .staging
            .as_ref()
            .ok_or_else(|| "missing staging texture".to_owned())?
            .2;
        unsafe {
            self.context.CopyResource(staging, &tex);
        }
        // Release the WGC frame before mapping the staging texture.
        drop(frame);

        if resized {
            self.pool_size = content_size;
            let _ = self.pool.Recreate(
                &self.d3d_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_size,
            );
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("D3D11 Map staging failed: {e}"))?;
        }
        let row_bytes = (width * 4) as usize;
        let mut bgra = vec![0u8; row_bytes * height as usize];
        let src_pitch = mapped.RowPitch as usize;
        unsafe {
            let src_ptr = mapped.pData as *const u8;
            for y in 0..height as usize {
                let src_row = std::slice::from_raw_parts(src_ptr.add(y * src_pitch), row_bytes);
                bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
            }
            self.context.Unmap(staging, 0);
        }

        Ok(Some(CapturedFrame {
            width,
            height,
            bgra,
            system_relative_time_100ns: rel_time,
            resized,
        }))
    }

    /// Explicitly tear down event handlers, capture session, and frame pool.
    pub fn close(&mut self) {
        if let Some(token) = self.frame_token.take() {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        if let Some(token) = self.closed_token.take() {
            let _ = self.item.RemoveClosed(token);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl Drop for WgcSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Write a tightly packed 32bpp BGRA buffer to a PNG file via WIC.
pub fn save_bgra_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC factory failed: {e}"))?;
        let stream = factory
            .CreateStream()
            .map_err(|e| format!("WIC CreateStream failed: {e}"))?;
        let wide_path = HSTRING::from(path.as_os_str());
        // GENERIC_WRITE = 0x40000000
        stream
            .InitializeFromFilename(&wide_path, 0x4000_0000)
            .map_err(|e| format!("WIC InitializeFromFilename failed: {e}"))?;
        let encoder = factory
            .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
            .map_err(|e| format!("WIC CreateEncoder failed: {e}"))?;
        encoder
            .Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(|e| format!("WIC encoder Initialize failed: {e}"))?;
        let mut frame = None;
        encoder
            .CreateNewFrame(&mut frame, std::ptr::null_mut())
            .map_err(|e| format!("WIC CreateNewFrame failed: {e}"))?;
        let frame = frame.ok_or_else(|| "WIC CreateNewFrame returned None".to_owned())?;
        frame
            .Initialize(None)
            .map_err(|e| format!("WIC frame Initialize failed: {e}"))?;
        frame
            .SetSize(width, height)
            .map_err(|e| format!("WIC SetSize failed: {e}"))?;
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        frame
            .SetPixelFormat(&mut fmt)
            .map_err(|e| format!("WIC SetPixelFormat failed: {e}"))?;
        frame
            .WritePixels(height, width * 4, bgra)
            .map_err(|e| format!("WIC WritePixels failed: {e}"))?;
        frame
            .Commit()
            .map_err(|e| format!("WIC frame Commit failed: {e}"))?;
        encoder
            .Commit()
            .map_err(|e| format!("WIC encoder Commit failed: {e}"))?;
    }
    Ok(())
}

/// Capture one PNG frame from `pid`'s main window using WGC + WIC.
pub fn capture_screenshot(
    pid: u32,
    path: &Path,
    focus: bool,
    restore: bool,
) -> Result<WgcScreenshotResult, String> {
    let _com = ComGuard::new()?;
    let hwnd = find_main_window_for_pid(pid)?;
    prepare_window(hwnd, focus, restore)?;
    let foreground = is_window_foreground(hwnd);
    let mut session = WgcSession::start(hwnd)?;
    let seq_before = session.sequence();
    let frame = session.grab_next_frame(Some(seq_before), Duration::from_secs(5))?;
    session.close();
    save_bgra_png(path, frame.width, frame.height, &frame.bgra)?;
    Ok(WgcScreenshotResult {
        width: frame.width,
        height: frame.height,
        foreground,
    })
}
