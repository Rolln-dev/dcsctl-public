//! Step 0 probe for Windows Graphics Capture (WGC).
//!
//! Usage:
//!   cargo run --example wgc_probe
//!   cargo run --example wgc_probe -- --pid <PID> [--out-dir <DIR>]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Interface, Result as WinResult, BOOL, HSTRING};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, DXGI_ERROR_WAIT_TIMEOUT};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, PeekMessageW, PostQuitMessage,
    RegisterClassW, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, HWND_TOP, MSG, PM_REMOVE,
    SW_SHOWNOACTIVATE, WM_DESTROY, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOPMOST,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

static TARGET_COLOR: AtomicU32 = AtomicU32::new(0x000000FF); // COLORREF: 0x00BBGGRR (Red)

const COLORS: [u32; 4] = [
    0x000000FF, // Red (BGR: FF,00,00 -> RGB: 255,0,0)
    0x0000FF00, // Green
    0x00FF0000, // Blue
    0x0000FFFF, // Yellow
];

unsafe extern "system" fn target_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER => {
            static IDX: AtomicU32 = AtomicU32::new(1);
            let next = IDX.fetch_add(1, Ordering::Relaxed) as usize % COLORS.len();
            TARGET_COLOR.store(COLORS[next], Ordering::Relaxed);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let brush = CreateSolidBrush(COLORREF(TARGET_COLOR.load(Ordering::Relaxed)));
            FillRect(hdc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn cover_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            // Distinct magenta/purple cover color (R=200, G=40, B=200 -> 0x00C828C8)
            let brush = CreateSolidBrush(COLORREF(0x00C828C8));
            FillRect(hdc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn find_main_window_for_pid(pid: u32) -> Option<HWND> {
    struct Search {
        pid: u32,
        hwnd: Option<HWND>,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut Search);
        let mut win_pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
        if win_pid == state.pid && IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
            state.hwnd = Some(hwnd);
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut search = Search { pid, hwnd: None };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut search as *mut Search as isize));
    }
    search.hwnd
}

struct CapturedFrame {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

fn create_d3d11() -> WinResult<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice)> {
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
    let device = device.expect("d3d11 device");
    let context = context.expect("d3d11 context");
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? };
    let d3d_device: IDirect3DDevice = inspectable.cast()?;
    Ok((device, context, d3d_device))
}

fn save_bgra_png(path: &Path, width: u32, height: u32, bgra: &[u8]) -> WinResult<()> {
    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        let wide_path = HSTRING::from(path.as_os_str());
        // GENERIC_WRITE = 0x40000000
        stream.InitializeFromFilename(&wide_path, 0x4000_0000)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.expect("wic frame");
        frame.Initialize(None)?;
        frame.SetSize(width, height)?;
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut fmt)?;
        let stride = width * 4;
        frame.WritePixels(height, stride, bgra)?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

struct WgcSession {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: Option<i64>,
    latest: Arc<(Mutex<u64>, Condvar)>,
}

impl WgcSession {
    fn start(hwnd: HWND) -> WinResult<(Self, String)> {
        let (device, context, d3d_device) = create_d3d11()?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
        let size = item.Size()?;
        if size.Width <= 0 || size.Height <= 0 {
            eprintln!(
                "GraphicsCaptureItem returned empty size {}x{} (DisplayName={:?})",
                size.Width,
                size.Height,
                item.DisplayName()
            );
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let latest = Arc::new((Mutex::new(0u64), Condvar::new()));
        let latest_cb = Arc::clone(&latest);
        let frame_token = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            let (lock, cvar) = &*latest_cb;
            let mut seq = lock.lock().unwrap();
            *seq += 1;
            cvar.notify_all();
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);

        // Try borderless access request with a 2s timeout + SetIsBorderRequired(false)
        let border_note = match GraphicsCaptureAccess::RequestAccessAsync(
            GraphicsCaptureAccessKind::Borderless,
        ) {
            Ok(op) => {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut timed_out = false;
                // AsyncStatus::Started == 0
                while op.Status().map(|s| s.0 == 0).unwrap_or(false) {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if timed_out {
                    let _ = op.Cancel();
                    let set_res = session.SetIsBorderRequired(false);
                    format!(
                        "RequestAccess timed out after 2s, SetIsBorderRequired(false)={set_res:?}"
                    )
                } else {
                    match op.GetResults() {
                        Ok(status) => {
                            let set_res = session.SetIsBorderRequired(false);
                            let read_back = session.IsBorderRequired();
                            format!("RequestAccess={status:?}, SetIsBorderRequired(false)={set_res:?}, IsBorderRequired()={read_back:?}")
                        }
                        Err(e) => {
                            let set_res = session.SetIsBorderRequired(false);
                            format!("RequestAccess.GetResults err={e:?}, SetIsBorderRequired(false)={set_res:?}")
                        }
                    }
                }
            }
            Err(e) => {
                let set_res = session.SetIsBorderRequired(false);
                format!("RequestAccessAsync err={e:?}, SetIsBorderRequired(false)={set_res:?}")
            }
        };

        session.StartCapture()?;
        Ok((
            Self {
                device,
                context,
                pool,
                session,
                frame_token: Some(frame_token),
                latest,
            },
            border_note,
        ))
    }

    fn close(&mut self) {
        if let Some(token) = self.frame_token.take() {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }

    fn grab_next_frame(&self, timeout: Duration) -> WinResult<CapturedFrame> {
        let (lock, cvar) = &*self.latest;
        let start_seq = *lock.lock().unwrap();
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(frame) = self.pool.TryGetNextFrame() {
                let content_size = frame.ContentSize()?;
                let surface = frame.Surface()?;
                let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&mut desc) };
                let width = (content_size.Width as u32).min(desc.Width);
                let height = (content_size.Height as u32).min(desc.Height);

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
                        .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                }
                let staging = staging.expect("staging texture");
                unsafe {
                    self.context.CopyResource(&staging, &tex);
                }
                // Release the WGC frame immediately before mapping/copying to CPU
                drop(frame);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                unsafe {
                    self.context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                }
                let mut bgra = vec![0u8; (width * height * 4) as usize];
                let row_bytes = (width * 4) as usize;
                let src_pitch = mapped.RowPitch as usize;
                unsafe {
                    let src_ptr = mapped.pData as *const u8;
                    for y in 0..height as usize {
                        let src_row =
                            std::slice::from_raw_parts(src_ptr.add(y * src_pitch), row_bytes);
                        bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
                    }
                    self.context.Unmap(&staging, 0);
                }
                return Ok(CapturedFrame {
                    width,
                    height,
                    bgra,
                });
            }

            let mut seq = lock.lock().unwrap();
            if *seq > start_seq {
                continue;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err(windows::core::Error::from_hresult(DXGI_ERROR_WAIT_TIMEOUT));
            }
            let (guard, wait_res) = cvar.wait_timeout(seq, rem).unwrap();
            seq = guard;
            if wait_res.timed_out() && *seq == start_seq {
                // One last TryGetNextFrame attempt on next loop or timeout
                if Instant::now() >= deadline {
                    return Err(windows::core::Error::from_hresult(DXGI_ERROR_WAIT_TIMEOUT));
                }
            }
        }
    }
}

impl Drop for WgcSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn center_rgb(frame: &CapturedFrame) -> (u8, u8, u8) {
    let x = frame.width / 2;
    let y = frame.height / 2;
    let idx = ((y * frame.width + x) * 4) as usize;
    // BGRA -> RGB
    (frame.bgra[idx + 2], frame.bgra[idx + 1], frame.bgra[idx])
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Hard watchdog so the probe can never hang indefinitely.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(30));
        eprintln!("wgc_probe watchdog timeout (30s); forcing exit");
        std::process::exit(2);
    });

    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let args: Vec<String> = std::env::args().collect();
    let mut pid_arg: Option<u32> = None;
    let mut out_dir = PathBuf::from("target/capture-probe");
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--pid" => {
                i += 1;
                pid_arg = Some(args[i].parse()?);
            }
            "--out-dir" => {
                i += 1;
                out_dir = PathBuf::from(&args[i]);
            }
            other => {
                return Err(format!("unknown argument: {other}").into());
            }
        }
        i += 1;
    }

    std::fs::create_dir_all(&out_dir)?;

    if let Some(pid) = pid_arg {
        let hwnd = find_main_window_for_pid(pid)
            .ok_or_else(|| format!("no visible non-minimized main window for pid {pid}"))?;
        let (wgc, border_note) = WgcSession::start(hwnd)?;
        println!("PID {pid} border: {border_note}");
        for idx in 1..=3 {
            let frame = wgc.grab_next_frame(Duration::from_secs(5))?;
            let out = out_dir.join(format!("pid_{pid}_{idx}.png"));
            save_bgra_png(&out, frame.width, frame.height, &frame.bgra)?;
            println!(
                "frame {idx}: {}x{} center_rgb={:?} -> {}",
                frame.width,
                frame.height,
                center_rgb(&frame),
                out.display()
            );
            if idx < 3 {
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        unsafe {
            CoUninitialize();
            RoUninitialize();
        }
        return Ok(());
    }

    // Self-test mode with plain Win32 windows on a dedicated UI thread
    let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel::<isize>();
    let (cover_tx, cover_rx) = std::sync::mpsc::channel::<()>();
    let (quit_tx, quit_rx) = std::sync::mpsc::channel::<()>();

    let ui_thread = std::thread::spawn(move || {
        let hinstance = unsafe { GetModuleHandleW(None).expect("GetModuleHandleW") };
        let target_class = w!("WgcProbeTargetClass");
        let cover_class = w!("WgcProbeCoverClass");

        unsafe {
            let wc_target = WNDCLASSW {
                lpfnWndProc: Some(target_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: target_class,
                ..Default::default()
            };
            RegisterClassW(&wc_target);

            let wc_cover = WNDCLASSW {
                lpfnWndProc: Some(cover_wndproc),
                hInstance: hinstance.into(),
                lpszClassName: cover_class,
                ..Default::default()
            };
            RegisterClassW(&wc_cover);
        }

        let target_hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                target_class,
                w!("WGC Probe Target"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                480,
                360,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .expect("CreateWindowExW target")
        };
        unsafe {
            let _ = ShowWindow(target_hwnd, SW_SHOWNOACTIVATE);
            let _ = windows::Win32::Graphics::Gdi::UpdateWindow(target_hwnd);
            SetTimer(Some(target_hwnd), 1, 350, None);
        }
        let _ = hwnd_tx.send(target_hwnd.0 as isize);

        let mut cover_hwnd: Option<HWND> = None;
        let mut msg = MSG::default();
        loop {
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            if cover_rx.try_recv().is_ok() && cover_hwnd.is_none() {
                let ch = unsafe {
                    CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                        cover_class,
                        w!("WGC Probe Cover"),
                        WS_POPUP | WS_VISIBLE,
                        60,
                        60,
                        600,
                        460,
                        None,
                        None,
                        Some(hinstance.into()),
                        None,
                    )
                    .expect("CreateWindowExW cover")
                };
                unsafe {
                    let _ = ShowWindow(ch, SW_SHOWNOACTIVATE);
                    let _ = SetWindowPos(ch, Some(HWND_TOP), 60, 60, 600, 460, Default::default());
                    let _ = windows::Win32::Graphics::Gdi::UpdateWindow(ch);
                }
                cover_hwnd = Some(ch);
            }
            if quit_rx.try_recv().is_ok() {
                unsafe {
                    if let Some(ch) = cover_hwnd {
                        let _ = DestroyWindow(ch);
                    }
                    let _ = DestroyWindow(target_hwnd);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let target_hwnd = HWND(hwnd_rx.recv()? as *mut _);
    std::thread::sleep(Duration::from_millis(250));
    let mut rect = windows::Win32::Foundation::RECT::default();
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(target_hwnd, &mut rect);
    }
    eprintln!(
        "target rect: {:?}, visible={}, iconic={}",
        (rect.left, rect.top, rect.right, rect.bottom),
        unsafe { IsWindowVisible(target_hwnd).as_bool() },
        unsafe { IsIconic(target_hwnd).as_bool() }
    );

    let (mut wgc, border_note) =
        WgcSession::start(target_hwnd).map_err(|e| format!("WgcSession::start failed: {e:?}"))?;
    println!("border: {border_note}");

    // Case 1: Target window in front
    let mut front_colors = BTreeSet::new();
    for idx in 1..=3 {
        std::thread::sleep(Duration::from_millis(450));
        let frame = wgc
            .grab_next_frame(Duration::from_secs(5))
            .map_err(|e| format!("front grab {idx} failed: {e:?}"))?;
        let rgb = center_rgb(&frame);
        front_colors.insert(rgb);
        let out = out_dir.join(format!("test_front_{idx}.png"));
        save_bgra_png(&out, frame.width, frame.height, &frame.bgra)
            .map_err(|e| format!("front save {idx} failed: {e:?}"))?;
        println!(
            "front {idx}: {}x{} center_rgb={rgb:?} -> {}",
            frame.width,
            frame.height,
            out.display()
        );
    }

    // Case 2: Cover window placed directly over target window
    let _ = cover_tx.send(());
    std::thread::sleep(Duration::from_millis(250));

    let mut covered_colors = BTreeSet::new();
    let mut saw_cover = false;
    for idx in 1..=3 {
        std::thread::sleep(Duration::from_millis(450));
        let frame = wgc.grab_next_frame(Duration::from_secs(5))?;
        let rgb = center_rgb(&frame);
        if rgb == (200, 40, 200) {
            saw_cover = true;
        }
        covered_colors.insert(rgb);
        let out = out_dir.join(format!("test_covered_{idx}.png"));
        save_bgra_png(&out, frame.width, frame.height, &frame.bgra)?;
        println!(
            "covered {idx}: {}x{} center_rgb={rgb:?} -> {}",
            frame.width,
            frame.height,
            out.display()
        );
    }

    // Close WGC session and pool before tearing down windows, then join UI thread with a timeout.
    wgc.close();
    drop(wgc);
    let _ = quit_tx.send(());
    let join_handle = std::thread::spawn(move || {
        let _ = ui_thread.join();
    });
    let join_deadline = Instant::now() + Duration::from_secs(3);
    while !join_handle.is_finished() && Instant::now() < join_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe {
        CoUninitialize();
        RoUninitialize();
    }

    println!("front_distinct_colors={}", front_colors.len());
    println!("covered_distinct_colors={}", covered_colors.len());
    println!("saw_cover={saw_cover}");

    if front_colors.len() < 2 {
        return Err("front frames did not change".into());
    }
    if saw_cover || covered_colors.len() < 2 {
        return Err("covered frames either showed cover or did not change".into());
    }

    Ok(())
}
