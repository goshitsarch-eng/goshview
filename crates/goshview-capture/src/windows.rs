//! Windows display listing and screen capture.
//!
//! Uses DXGI Desktop Duplication (`IDXGIOutput1::DuplicateOutput`) as the
//! primary capture path, falling back automatically to GDI `BitBlt` when DXGI
//! cannot attach (e.g. headless/RDP sessions or secure desktops).

use std::error::Error as StdError;
use std::fmt;
use std::sync::Once;
use std::time::{Duration, Instant};

use goshview_media::{BoxError, Display, Frame, PixelFormat, Pixels, ScreenCapture};
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DEVMODEW, DIB_RGB_COLORS, DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors,
    EnumDisplaySettingsW, GetDC, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO,
    MONITORINFOEXW, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    PROCESS_PER_MONITOR_DPI_AWARE, SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR, HICON,
    ICONINFO, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_IBEAM, IDC_NO, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
    MONITORINFOF_PRIMARY,
};
use windows::core::{BOOL, Interface, PCWSTR};

use crate::CaptureOptions;
use crate::pacing::{Pacer, Settle};

#[derive(Debug)]
pub struct WinCaptureError(String);

impl fmt::Display for WinCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for WinCaptureError {}

fn err(msg: impl Into<String>) -> BoxError {
    Box::new(WinCaptureError(msg.into()))
}

fn device_name_to_id(name: &str) -> String {
    name.rsplit('\\').next().unwrap_or(name).to_owned()
}

fn utf16_z(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}

/// Enables Per-Monitor DPI Awareness V2 once per process so DXGI, GDI, and
/// input APIs work in real physical pixels instead of DPI-virtualized sizes.
pub fn ensure_dpi_aware() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // SAFETY: process-wide Win32 DPI awareness opt-in; safe to call even
        // if already set via application manifest (returns an ignored error).
        unsafe {
            if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
                let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
            }
        }
    });
}

/// Raises the Windows scheduler timer resolution to 1 ms while active so
/// frame pacing sleeps don't round up to 15.6 ms system ticks.
struct TimerResolution(bool);

impl TimerResolution {
    fn request_1ms() -> Self {
        // SAFETY: paired with `timeEndPeriod(1)` in `Drop` iff `timeBeginPeriod` returned 0.
        let ok = unsafe { timeBeginPeriod(1) == 0 };
        Self(ok)
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful `timeBeginPeriod(1)` above.
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

fn monitor_scale(monitor: HMONITOR) -> f32 {
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    // SAFETY: `monitor` is a valid HMONITOR from DXGI or EnumDisplayMonitors.
    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() }
        && dpi_x > 0
    {
        dpi_x as f32 / 96.0
    } else {
        1.0
    }
}

/// Lists every active Windows desktop monitor.
pub fn list_displays() -> Result<Vec<Display>, BoxError> {
    ensure_dpi_aware();
    let mut found = list_dxgi_displays().unwrap_or_default();
    if found.is_empty() {
        found = list_gdi_displays();
    }
    Ok(found)
}

fn list_dxgi_displays() -> windows::core::Result<Vec<Display>> {
    // SAFETY: DXGI factory/adapters/outputs are COM objects managed by `windows`.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut displays = Vec::new();
        let mut a = 0u32;
        loop {
            let adapter = match factory.EnumAdapters1(a) {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error),
            };
            a += 1;
            let mut o = 0u32;
            loop {
                let output = match adapter.EnumOutputs(o) {
                    Ok(output) => output,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error),
                };
                o += 1;
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let device = utf16_z(&desc.DeviceName);
                let id = device_name_to_id(&device);
                if displays
                    .iter()
                    .any(|d: &Display| d.id.eq_ignore_ascii_case(&id))
                {
                    continue;
                }
                let rect = desc.DesktopCoordinates;
                let width = (rect.right - rect.left).max(0) as u32;
                let height = (rect.bottom - rect.top).max(0) as u32;
                if width == 0 || height == 0 {
                    continue;
                }
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let primary = GetMonitorInfoW(desc.Monitor, &mut mi).as_bool()
                    && (mi.dwFlags & MONITORINFOF_PRIMARY) != 0;
                let scale = monitor_scale(desc.Monitor);
                let mut mode = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let refresh_hz = if EnumDisplaySettingsW(
                    PCWSTR(desc.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut mode,
                )
                .as_bool()
                    && mode.dmDisplayFrequency > 1
                {
                    mode.dmDisplayFrequency
                } else {
                    60
                };
                displays.push(Display {
                    name: id.clone(),
                    id,
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                    refresh_hz,
                    scale,
                    primary,
                    headless: false,
                });
            }
        }
        Ok(displays)
    }
}

fn list_gdi_displays() -> Vec<Display> {
    unsafe extern "system" fn callback(
        monitor: HMONITOR,
        _dc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` points to `Vec<Display>` live for the duration of EnumDisplayMonitors.
        let displays = unsafe { &mut *(data.0 as *mut Vec<Display>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `info` is valid and properly sized.
        if unsafe { GetMonitorInfoW(monitor, (&raw mut info.monitorInfo)).as_bool() } {
            let rect = info.monitorInfo.rcMonitor;
            let width = (rect.right - rect.left).max(0) as u32;
            let height = (rect.bottom - rect.top).max(0) as u32;
            if width > 0 && height > 0 {
                let device = utf16_z(&info.szDevice);
                let id = device_name_to_id(&device);
                let primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
                let scale = monitor_scale(monitor);
                displays.push(Display {
                    name: id.clone(),
                    id,
                    x: rect.left,
                    y: rect.top,
                    width,
                    height,
                    refresh_hz: 60,
                    scale,
                    primary,
                    headless: false,
                });
            }
        }
        BOOL(1)
    }
    let mut displays = Vec::new();
    // SAFETY: `displays` outlives the synchronous EnumDisplayMonitors call.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM((&raw mut displays) as isize),
        );
    }
    displays
}

struct DxgiDuplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl DxgiDuplicator {
    fn open(target_id: &str) -> windows::core::Result<(Self, Display)> {
        // SAFETY: DXGI / D3D11 COM objects created and released cleanly via RAII.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut chosen: Option<(IDXGIAdapter1, IDXGIOutput1, Display)> = None;
            let mut a = 0u32;
            'adapters: loop {
                let adapter = match factory.EnumAdapters1(a) {
                    Ok(adapter) => adapter,
                    Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(error) => return Err(error),
                };
                a += 1;
                let mut o = 0u32;
                loop {
                    let output = match adapter.EnumOutputs(o) {
                        Ok(output) => output,
                        Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(error) => return Err(error),
                    };
                    o += 1;
                    let Ok(desc) = output.GetDesc() else {
                        continue;
                    };
                    if !desc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    let device_name = utf16_z(&desc.DeviceName);
                    let id = device_name_to_id(&device_name);
                    let rect = desc.DesktopCoordinates;
                    let width = (rect.right - rect.left).max(0) as u32;
                    let height = (rect.bottom - rect.top).max(0) as u32;
                    if width == 0 || height == 0 {
                        continue;
                    }
                    let mut mi = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let primary = GetMonitorInfoW(desc.Monitor, &mut mi).as_bool()
                        && (mi.dwFlags & MONITORINFOF_PRIMARY) != 0;
                    let mut mode = DEVMODEW {
                        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                        ..Default::default()
                    };
                    let refresh_hz = if EnumDisplaySettingsW(
                        PCWSTR(desc.DeviceName.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &mut mode,
                    )
                    .as_bool()
                        && mode.dmDisplayFrequency > 1
                    {
                        mode.dmDisplayFrequency
                    } else {
                        60
                    };
                    let scale = monitor_scale(desc.Monitor);
                    let disp = Display {
                        name: id.clone(),
                        id: id.clone(),
                        x: rect.left,
                        y: rect.top,
                        width,
                        height,
                        refresh_hz,
                        scale,
                        primary,
                        headless: false,
                    };
                    let out1: IDXGIOutput1 = output.cast()?;
                    let exact = !target_id.is_empty() && id.eq_ignore_ascii_case(target_id);
                    if exact {
                        chosen = Some((adapter, out1, disp));
                        break 'adapters;
                    }
                    if target_id.is_empty() && primary {
                        chosen = Some((adapter, out1, disp));
                        break 'adapters;
                    }
                    if chosen.is_none() {
                        chosen = Some((adapter.clone(), out1, disp));
                    }
                }
            }
            let (adapter, output1, disp) = chosen.ok_or(DXGI_ERROR_NOT_FOUND)?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.ok_or(DXGI_ERROR_NOT_FOUND)?;
            let context = context.ok_or(DXGI_ERROR_NOT_FOUND)?;
            let duplication = output1.DuplicateOutput(&device)?;
            Ok((
                Self {
                    device,
                    context,
                    duplication,
                    staging: None,
                },
                disp,
            ))
        }
    }

    fn ensure_staging(
        &mut self,
        width: u32,
        height: u32,
    ) -> windows::core::Result<ID3D11Texture2D> {
        if let Some((tex, w, h)) = &self.staging
            && *w == width
            && *h == height
        {
            return Ok(tex.clone());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: valid D3D11 staging texture descriptor.
        unsafe {
            self.device.CreateTexture2D(&desc, None, Some(&mut tex))?;
        }
        let tex = tex.ok_or(DXGI_ERROR_NOT_FOUND)?;
        self.staging = Some((tex.clone(), width, height));
        Ok(tex)
    }

    fn acquire(
        &mut self,
        wait_ms: u32,
        has_frame: bool,
        show_cursor: bool,
        out: &mut Vec<u8>,
    ) -> windows::core::Result<Option<(u32, u32)>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: paired with ReleaseFrame on Ok.
        unsafe {
            match self
                .duplication
                .AcquireNextFrame(wait_ms, &mut info, &mut resource)
            {
                Ok(()) => {}
                Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(error) => return Err(error),
            }
            // When only the hardware pointer moved and the viewer renders its
            // own cursor, skip the full-screen GPU readback and encode.
            if has_frame && !show_cursor && info.LastPresentTime == 0 && info.AccumulatedFrames == 0
            {
                let _ = self.duplication.ReleaseFrame();
                return Ok(None);
            }
            let copied = (|| -> windows::core::Result<Option<(u32, u32)>> {
                let Some(resource) = resource else {
                    return Ok(None);
                };
                let src: ID3D11Texture2D = resource.cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                src.GetDesc(&mut desc);
                if desc.Width == 0 || desc.Height == 0 {
                    return Ok(None);
                }
                let staging = self.ensure_staging(desc.Width, desc.Height)?;
                self.context.CopyResource(&staging, &src);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row_bytes = (desc.Width as usize) * 4;
                let height = desc.Height as usize;
                let pitch = mapped.RowPitch as usize;
                out.resize(row_bytes * height, 0);
                if !mapped.pData.is_null() && pitch >= row_bytes {
                    let src_base = mapped.pData.cast::<u8>();
                    for y in 0..height {
                        let src_row =
                            std::slice::from_raw_parts(src_base.add(y * pitch), row_bytes);
                        out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
                    }
                }
                self.context.Unmap(&staging, 0);
                Ok(Some((desc.Width, desc.Height)))
            })();
            let _ = self.duplication.ReleaseFrame();
            copied
        }
    }
}

struct GdiGrabber {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    width: u32,
    height: u32,
}

// SAFETY: `GdiGrabber` is used only from the video capture thread that owns `WindowsCapture`.
unsafe impl Send for GdiGrabber {}

impl GdiGrabber {
    fn new(width: u32, height: u32) -> Result<Self, BoxError> {
        // SAFETY: creates a 32bpp top-down DIBSection and selects it into a memory DC.
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            let _ = ReleaseDC(None, screen);
            if dc.is_invalid() {
                return Err(err("CreateCompatibleDC failed"));
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| {
                    let _ = DeleteDC(dc);
                    err(format!("CreateDIBSection failed: {e}"))
                })?;
            if bits.is_null() {
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                let _ = DeleteDC(dc);
                return Err(err("CreateDIBSection returned null bits"));
            }
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            Ok(Self {
                dc,
                bitmap,
                old,
                bits: bits.cast::<u8>(),
                width,
                height,
            })
        }
    }

    fn capture(
        &mut self,
        origin_x: i32,
        origin_y: i32,
        show_cursor: bool,
        out: &mut Vec<u8>,
    ) -> bool {
        // SAFETY: BitBlt into our memory DC whose DIB has exact dimensions `width x height`.
        unsafe {
            let screen = GetDC(None);
            let ok = BitBlt(
                self.dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(screen),
                origin_x,
                origin_y,
                SRCCOPY | CAPTUREBLT,
            )
            .is_ok();
            let _ = ReleaseDC(None, screen);
            if !ok {
                return false;
            }
            if show_cursor {
                draw_cursor_onto_dc(self.dc, origin_x, origin_y);
            }
            let bytes = (self.width as usize) * (self.height as usize) * 4;
            let src = std::slice::from_raw_parts(self.bits, bytes);
            let changed = out.len() != bytes || out.as_slice() != src;
            if changed {
                out.resize(bytes, 0);
                out.copy_from_slice(src);
            }
            changed
        }
    }
}

impl Drop for GdiGrabber {
    fn drop(&mut self) {
        // SAFETY: restores previous GDI object and deletes DIB and DC.
        unsafe {
            let _ = SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

unsafe fn draw_cursor_onto_dc(dc: HDC, origin_x: i32, origin_y: i32) {
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetCursorInfo(&mut ci).is_err() }
        || (ci.flags.0 & CURSOR_SHOWING.0) == 0
        || ci.hCursor.is_invalid()
    {
        return;
    }
    let mut ii = ICONINFO::default();
    let (mut hx, mut hy) = (0i32, 0i32);
    if unsafe { GetIconInfo(HICON(ci.hCursor.0), &mut ii).is_ok() } {
        hx = ii.xHotspot as i32;
        hy = ii.yHotspot as i32;
        if !ii.hbmColor.is_invalid() {
            let _ = unsafe { DeleteObject(HGDIOBJ(ii.hbmColor.0)) };
        }
        if !ii.hbmMask.is_invalid() {
            let _ = unsafe { DeleteObject(HGDIOBJ(ii.hbmMask.0)) };
        }
    }
    let _ = unsafe {
        DrawIconEx(
            dc,
            ci.ptScreenPos.x - origin_x - hx,
            ci.ptScreenPos.y - origin_y - hy,
            HICON(ci.hCursor.0),
            0,
            0,
            0,
            None,
            DI_NORMAL,
        )
    };
}

/// Maps the current Windows system cursor handle to an index in `CURSOR_SHAPES`.
fn query_cursor_shape() -> Option<u8> {
    // SAFETY: `GetCursorInfo` and `LoadCursorW` for system IDC_* handles require no cleanup.
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return Some(0);
        }
        if (ci.flags.0 & CURSOR_SHOWING.0) == 0 {
            return Some(1); // "none"
        }
        let table: [(PCWSTR, u8); 12] = [
            (IDC_ARROW, 0),        // "default"
            (IDC_IBEAM, 2),        // "text"
            (IDC_HAND, 3),         // "pointer"
            (IDC_SIZEWE, 4),       // "ew-resize"
            (IDC_SIZENS, 5),       // "ns-resize"
            (IDC_SIZENWSE, 6),     // "nwse-resize"
            (IDC_SIZENESW, 7),     // "nesw-resize"
            (IDC_SIZEALL, 8),      // "move"
            (IDC_WAIT, 9),         // "wait"
            (IDC_APPSTARTING, 10), // "progress"
            (IDC_CROSS, 11),       // "crosshair"
            (IDC_NO, 12),          // "not-allowed"
        ];
        for (idc, index) in table {
            if let Ok(handle) = LoadCursorW(None, idc)
                && handle == HCURSOR(ci.hCursor.0)
            {
                return Some(index);
            }
        }
        Some(0)
    }
}

enum Source {
    Dxgi(DxgiDuplicator),
    Gdi(GdiGrabber),
}

pub struct WindowsCapture {
    display: Display,
    source: Source,
    pacer: Pacer,
    settle: Settle,
    show_cursor: bool,
    buffer: Vec<u8>,
    width: u32,
    height: u32,
    has_frame: bool,
    quiet_since: Option<Instant>,
    next_ask: Instant,
    _timer: TimerResolution,
}

impl WindowsCapture {
    pub fn start(options: &CaptureOptions) -> Result<Self, BoxError> {
        ensure_dpi_aware();
        let timer = TimerResolution::request_1ms();
        let fps = if options.max_fps == 0 {
            60
        } else {
            options.max_fps
        };
        let now = Instant::now();
        let (source, display) = match DxgiDuplicator::open(&options.display_id) {
            Ok((dxgi, display)) => (Source::Dxgi(dxgi), display),
            Err(_) => {
                let displays = list_displays()?;
                let display = displays
                    .iter()
                    .find(|d| {
                        !options.display_id.is_empty()
                            && d.id.eq_ignore_ascii_case(&options.display_id)
                    })
                    .or_else(|| displays.iter().find(|d| d.primary))
                    .or_else(|| displays.first())
                    .cloned()
                    .ok_or_else(|| err("no Windows display available to capture"))?;
                let gdi = GdiGrabber::new(display.width, display.height)?;
                (Source::Gdi(gdi), display)
            }
        };
        let (width, height) = (display.width, display.height);
        Ok(Self {
            display,
            source,
            pacer: Pacer::new(fps),
            settle: Settle::new(now),
            show_cursor: options.show_cursor,
            buffer: Vec::new(),
            width,
            height,
            has_frame: false,
            quiet_since: None,
            next_ask: now,
            _timer: timer,
        })
    }

    fn switch_to_gdi(&mut self) -> Result<(), BoxError> {
        let gdi = GdiGrabber::new(self.display.width, self.display.height)?;
        self.source = Source::Gdi(gdi);
        Ok(())
    }
}

impl ScreenCapture for WindowsCapture {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<Frame<'_>>, BoxError> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            // Emit settle repeat if due and we already have a captured picture.
            if self.has_frame
                && let Some(due) = self.settle.due(self.pacer.interval(), self.quiet_since)
                && now >= due
            {
                self.settle.step(now);
                return Ok(Some(Frame {
                    width: self.width,
                    height: self.height,
                    pixels: Pixels::Memory {
                        data: &self.buffer,
                        stride: self.width * 4,
                        format: PixelFormat::Xrgb8888,
                    },
                    captured: now,
                    y_invert: false,
                    settle: true,
                    cursor_shape: query_cursor_shape(),
                }));
            }

            if now >= deadline {
                return Ok(None);
            }
            if now < self.next_ask {
                let wait = (self.next_ask - now).min(deadline - now);
                std::thread::sleep(wait);
                continue;
            }

            let wait_ms = (deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u32)
                .clamp(1, 50);

            match &mut self.source {
                Source::Dxgi(dxgi) => {
                    match dxgi.acquire(wait_ms, self.has_frame, self.show_cursor, &mut self.buffer)
                    {
                        Ok(Some((w, h))) => {
                            let captured = Instant::now();
                            self.width = w;
                            self.height = h;
                            self.has_frame = true;
                            self.quiet_since = None;
                            self.settle.frame_ready(captured);
                            self.next_ask =
                                self.pacer.frame_ready(captured, self.display.refresh_hz);
                            return Ok(Some(Frame {
                                width: self.width,
                                height: self.height,
                                pixels: Pixels::Memory {
                                    data: &self.buffer,
                                    stride: self.width * 4,
                                    format: PixelFormat::Xrgb8888,
                                },
                                captured,
                                y_invert: false,
                                settle: false,
                                cursor_shape: query_cursor_shape(),
                            }));
                        }
                        Ok(None) => {
                            self.quiet_since.get_or_insert_with(Instant::now);
                        }
                        Err(error) if error.code() == DXGI_ERROR_ACCESS_LOST => {
                            match DxgiDuplicator::open(&self.display.id) {
                                Ok((new_dxgi, disp)) => {
                                    self.display = disp;
                                    self.source = Source::Dxgi(new_dxgi);
                                }
                                Err(_) => self.switch_to_gdi()?,
                            }
                        }
                        Err(_) => {
                            self.switch_to_gdi()?;
                        }
                    }
                }
                Source::Gdi(gdi) => {
                    let changed = gdi.capture(
                        self.display.x,
                        self.display.y,
                        self.show_cursor,
                        &mut self.buffer,
                    );
                    let captured = Instant::now();
                    if changed || !self.has_frame {
                        self.width = gdi.width;
                        self.height = gdi.height;
                        self.has_frame = true;
                        self.quiet_since = None;
                        self.settle.frame_ready(captured);
                        self.next_ask = self.pacer.frame_ready(captured, self.display.refresh_hz);
                        return Ok(Some(Frame {
                            width: self.width,
                            height: self.height,
                            pixels: Pixels::Memory {
                                data: &self.buffer,
                                stride: self.width * 4,
                                format: PixelFormat::Xrgb8888,
                            },
                            captured,
                            y_invert: false,
                            settle: false,
                            cursor_shape: query_cursor_shape(),
                        }));
                    }
                    self.quiet_since.get_or_insert(captured);
                    self.next_ask = captured + self.pacer.interval();
                }
            }
        }
    }

    fn set_max_fps(&mut self, fps: u32) {
        let fps = if fps == 0 { 60 } else { fps };
        self.pacer.set_fps(fps);
    }

    fn set_show_cursor(&mut self, show: bool) {
        self.show_cursor = show;
    }

    fn request_settle(&mut self) {
        self.settle.request(Instant::now());
    }

    fn display_id(&self) -> String {
        self.display.id.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_display_id_from_gdi_device_name() {
        assert_eq!(device_name_to_id(r"\\.\DISPLAY1"), "DISPLAY1");
        assert_eq!(device_name_to_id("DISPLAY2"), "DISPLAY2");
    }

    #[test]
    fn lists_displays_without_panicking() {
        let displays = list_displays().unwrap();
        for d in &displays {
            assert!(!d.id.is_empty());
            assert!(d.width > 0 && d.height > 0);
        }
    }
}
