//! Windows input injection (`SendInput`) and clipboard (`CF_UNICODETEXT`,
//! `CF_HTML`, `CF_HDROP`).

#![allow(unsafe_code)]

use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use goshview_media::{GesturePhase, InputSink, Modifiers};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY, VK_HANGUL, VK_HANJA,
    VK_PAUSE,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, MONITORINFOF_PRIMARY, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
};
use windows::core::{BOOL, PCWSTR};

use crate::MAX_CLIPBOARD_BYTES;

const CONTROL_LEFT_SCAN: u8 = 0x1D;
const PAUSE_SLOT: u8 = 0xFE;
const HANGUL_SLOT: u8 = 0x7F;
const HANJA_SLOT: u8 = 0xFF;
const MAGNIFY_WHEEL_SCALE: f64 = 600.0;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

/// Encodes a W3C `KeyboardEvent.code` into an IBM PC AT Set-1 scan code
/// (bits 0..6 = scan code, bit 7 = E0 extended prefix; 0 = unmapped).
pub(crate) fn scan_code(code: &str) -> u8 {
    let bytes = code.as_bytes();
    if bytes.len() == 4 && code.starts_with("Key") && bytes[3].is_ascii_uppercase() {
        const LETTERS: [u8; 26] = [
            0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31,
            0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
        ];
        return LETTERS[(bytes[3] - b'A') as usize];
    }
    if bytes.len() == 6 && code.starts_with("Digit") && bytes[5].is_ascii_digit() {
        return if bytes[5] == b'0' {
            0x0B
        } else {
            0x02 + (bytes[5] - b'1')
        };
    }
    if bytes.len() == 7 && code.starts_with("Numpad") && bytes[6].is_ascii_digit() {
        const NUMPAD: [u8; 10] = [0x52, 0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49];
        return NUMPAD[(bytes[6] - b'0') as usize];
    }
    if let Some(rest) = code.strip_prefix('F')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = rest.parse::<usize>()
        && (1..=24).contains(&n)
    {
        const FUNCS: [u8; 24] = [
            0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44, 0x57, 0x58, 0x64, 0x65,
            0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x76,
        ];
        return FUNCS[n - 1];
    }
    match code {
        "Escape" => 0x01,
        "Minus" => 0x0C,
        "Equal" => 0x0D,
        "Backspace" => 0x0E,
        "Tab" => 0x0F,
        "BracketLeft" => 0x1A,
        "BracketRight" => 0x1B,
        "Enter" => 0x1C,
        "ControlLeft" => 0x1D,
        "Semicolon" => 0x27,
        "Quote" => 0x28,
        "Backquote" => 0x29,
        "ShiftLeft" => 0x2A,
        "Backslash" | "IntlHash" => 0x2B,
        "Comma" => 0x33,
        "Period" => 0x34,
        "Slash" => 0x35,
        "ShiftRight" => 0x36,
        "NumpadMultiply" => 0x37,
        "AltLeft" => 0x38,
        "Space" => 0x39,
        "CapsLock" => 0x3A,
        "NumLock" => 0x45,
        "Pause" => PAUSE_SLOT,
        "ScrollLock" => 0x46,
        "NumpadSubtract" => 0x4A,
        "NumpadAdd" => 0x4E,
        "NumpadDecimal" => 0x53,
        "IntlBackslash" => 0x56,
        "NumpadEqual" => 0x59,
        "KanaMode" => 0x70,
        "IntlRo" => 0x73,
        "Convert" => 0x79,
        "NonConvert" => 0x7B,
        "IntlYen" => 0x7D,
        "NumpadComma" => 0x7E,
        "Lang1" | "HangulMode" => HANGUL_SLOT,
        "Lang2" | "Hanja" => HANJA_SLOT,
        // Extended (E0-prefixed) keys: bit 7 set
        "MediaTrackPrevious" => 0x90,
        "MediaTrackNext" => 0x99,
        "NumpadEnter" => 0x9C,
        "ControlRight" => 0x9D,
        "AudioVolumeMute" => 0xA0,
        "MediaPlayPause" => 0xA2,
        "MediaStop" => 0xA4,
        "AudioVolumeDown" => 0xAE,
        "AudioVolumeUp" => 0xB0,
        "NumpadDivide" => 0xB5,
        "PrintScreen" => 0xB7,
        "AltRight" => 0xB8,
        "Home" => 0xC7,
        "ArrowUp" => 0xC8,
        "PageUp" => 0xC9,
        "ArrowLeft" => 0xCB,
        "ArrowRight" => 0xCD,
        "End" => 0xCF,
        "ArrowDown" => 0xD0,
        "PageDown" => 0xD1,
        "Insert" => 0xD2,
        "Delete" => 0xD3,
        "MetaLeft" => 0xDB,
        "MetaRight" => 0xDC,
        "ContextMenu" => 0xDD,
        _ => 0,
    }
}

fn step_axis(acc: &mut f64, delta: f64) -> i32 {
    const EPS: f64 = 1e-5;
    let clamped = delta.clamp(-2000.0, 2000.0);
    if (*acc > 0.0 && clamped < 0.0) || (*acc < 0.0 && clamped > 0.0) {
        *acc = 0.0;
    }
    *acc = (*acc + clamped).clamp(-2000.0, 2000.0);
    let whole = (*acc + if *acc >= 0.0 { EPS } else { -EPS }).trunc() as i32;
    if whole != 0 {
        *acc -= f64::from(whole);
        if acc.abs() < EPS {
            *acc = 0.0;
        }
    }
    whole
}

fn monitor_bounds(display_id: Option<&str>) -> RECT {
    struct Search<'a> {
        wanted: Option<&'a str>,
        matched: Option<RECT>,
        primary: Option<RECT>,
        first: Option<RECT>,
    }

    unsafe extern "system" fn callback(
        monitor: HMONITOR,
        _dc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` points to `Search` on the caller's stack.
        let search = unsafe { &mut *(data.0 as *mut Search<'_>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &raw mut info.monitorInfo).as_bool() } {
            let rect = info.monitorInfo.rcMonitor;
            if search.first.is_none() {
                search.first = Some(rect);
            }
            if (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0 {
                search.primary = Some(rect);
            }
            if let Some(wanted) = search.wanted {
                let end = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                let name = String::from_utf16_lossy(&info.szDevice[..end]);
                let id = name.rsplit('\\').next().unwrap_or(&name);
                if id.eq_ignore_ascii_case(wanted) {
                    search.matched = Some(rect);
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }

    let mut search = Search {
        wanted: display_id.filter(|id| !id.is_empty()),
        matched: None,
        primary: None,
        first: None,
    };
    // SAFETY: `search` lives through the synchronous EnumDisplayMonitors call.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM((&raw mut search) as isize),
        );
    }
    search
        .matched
        .or(search.primary)
        .or(search.first)
        .unwrap_or_else(|| {
            // SAFETY: querying primary screen metrics.
            unsafe {
                RECT {
                    left: 0,
                    top: 0,
                    right: GetSystemMetrics(SM_CXSCREEN).max(1),
                    bottom: GetSystemMetrics(SM_CYSCREEN).max(1),
                }
            }
        })
}

fn norm_coord(norm: f64, lo: i32, hi: i32, origin: i32, extent: i32) -> i32 {
    let clamped = if norm.is_finite() {
        norm.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let pixel = f64::from(lo) + clamped * f64::from((hi - lo - 1).max(0));
    let v_extent = f64::from(extent.max(1));
    let mapped = (((pixel - f64::from(origin)) + 0.5) * 65536.0 / v_extent).clamp(0.0, 65535.0);
    mapped.round() as i32
}

pub struct WindowsInput {
    bounds: RECT,
    buttons: u8,
    keys: [u64; 4],
    wheel_x: f64,
    wheel_y: f64,
    magnify_ctrl: bool,
    magnify_accum: f64,
}

impl WindowsInput {
    pub fn new(display_id: Option<&str>) -> Self {
        Self {
            bounds: monitor_bounds(display_id),
            buttons: 0,
            keys: [0; 4],
            wheel_x: 0.0,
            wheel_y: 0.0,
            magnify_ctrl: false,
            magnify_accum: 0.0,
        }
    }

    pub fn set_display(&mut self, display_id: &str) {
        self.release_all();
        self.bounds = monitor_bounds(Some(display_id));
    }

    fn send(&self, inputs: &[INPUT]) {
        // SAFETY: `inputs` is a valid slice of Win32 `INPUT` structs.
        unsafe {
            let _ = SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn mouse(&self, flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: u32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: x,
                    dy: y,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        self.send(&[input]);
    }

    fn send_scan(&self, encoded: u8, up: bool) {
        let ki = if matches!(encoded, PAUSE_SLOT | HANGUL_SLOT | HANJA_SLOT) {
            let vk = match encoded {
                PAUSE_SLOT => VK_PAUSE,
                HANGUL_SLOT => VK_HANGUL,
                _ => VK_HANJA,
            };
            KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            }
        } else {
            let mut flags = KEYEVENTF_SCANCODE;
            if (encoded & 0x80) != 0 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if up {
                flags |= KEYEVENTF_KEYUP;
            }
            KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: u16::from(encoded & 0x7F),
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            }
        };
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki },
        };
        self.send(&[input]);
    }

    fn is_key_held(&self, encoded: u8) -> bool {
        (self.keys[(encoded >> 6) as usize] & (1u64 << (encoded & 63))) != 0
    }

    fn release_magnify_ctrl(&mut self) {
        if self.magnify_ctrl {
            self.magnify_ctrl = false;
            if !self.is_key_held(CONTROL_LEFT_SCAN) {
                self.send_scan(CONTROL_LEFT_SCAN, true);
            }
        }
    }
}

impl InputSink for WindowsInput {
    fn pointer_move(&mut self, x: f64, y: f64) {
        // SAFETY: querying virtual desktop metrics.
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let dx = norm_coord(x, self.bounds.left, self.bounds.right, vx, vw);
        let dy = norm_coord(y, self.bounds.top, self.bounds.bottom, vy, vh);
        self.mouse(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            dx,
            dy,
            0,
        );
    }

    fn pointer_button(&mut self, button: u32, down: bool) {
        let Some(index) = usize::try_from(button).ok().filter(|&i| i < 5) else {
            return;
        };
        const DOWN: [MOUSE_EVENT_FLAGS; 5] = [
            MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_MIDDLEDOWN,
            MOUSEEVENTF_RIGHTDOWN,
            MOUSEEVENTF_XDOWN,
            MOUSEEVENTF_XDOWN,
        ];
        const UP: [MOUSE_EVENT_FLAGS; 5] = [
            MOUSEEVENTF_LEFTUP,
            MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_RIGHTUP,
            MOUSEEVENTF_XUP,
            MOUSEEVENTF_XUP,
        ];
        let data: [u32; 5] = [0, 0, 0, u32::from(XBUTTON1), u32::from(XBUTTON2)];
        let mask = 1u8 << index;
        if down && (self.buttons & mask) == 0 {
            self.buttons |= mask;
            self.mouse(DOWN[index], 0, 0, data[index]);
        } else if !down && (self.buttons & mask) != 0 {
            self.buttons &= !mask;
            self.mouse(UP[index], 0, 0, data[index]);
        }
    }

    fn scroll(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let step_y = step_axis(&mut self.wheel_y, -dy);
        let step_x = step_axis(&mut self.wheel_x, dx);
        if step_y != 0 {
            self.mouse(MOUSEEVENTF_WHEEL, 0, 0, step_y as u32);
        }
        if step_x != 0 {
            self.mouse(MOUSEEVENTF_HWHEEL, 0, 0, step_x as u32);
        }
    }

    fn key(&mut self, code: &str, down: bool, _modifiers: Modifiers) {
        let encoded = scan_code(code);
        if encoded == 0 {
            return;
        }
        let idx = (encoded >> 6) as usize;
        let bit = 1u64 << (encoded & 63);
        if down {
            if encoded == CONTROL_LEFT_SCAN && self.magnify_ctrl {
                self.magnify_ctrl = false;
            }
            self.send_scan(encoded, false);
            self.keys[idx] |= bit;
        } else if (self.keys[idx] & bit) != 0 {
            self.keys[idx] &= !bit;
            self.send_scan(encoded, true);
        }
    }

    fn text(&mut self, text: &str) {
        let mut events = Vec::new();
        for unit in text.encode_utf16() {
            for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
                events.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
        }
        if !events.is_empty() {
            self.send(&events);
        }
    }

    fn magnify(&mut self, phase: GesturePhase, position: Option<(f64, f64)>, amount: f64) {
        if phase == GesturePhase::End {
            self.release_magnify_ctrl();
            self.magnify_accum = 0.0;
            return;
        }
        if let Some((x, y)) = position {
            self.pointer_move(x, y);
        }
        if phase == GesturePhase::Begin {
            self.magnify_accum = 0.0;
        }
        if !self.magnify_ctrl && !self.is_key_held(CONTROL_LEFT_SCAN) {
            self.send_scan(CONTROL_LEFT_SCAN, false);
            self.magnify_ctrl = true;
        }
        if amount.is_finite() && amount != 0.0 {
            let scaled = amount.clamp(-4.0, 4.0) * MAGNIFY_WHEEL_SCALE;
            let delta = step_axis(&mut self.magnify_accum, scaled);
            if delta != 0 {
                self.mouse(MOUSEEVENTF_WHEEL, 0, 0, delta as u32);
            }
        }
    }

    fn release_all(&mut self) {
        self.release_magnify_ctrl();
        for word_idx in 0..4 {
            let mut word = std::mem::take(&mut self.keys[word_idx]);
            while word != 0 {
                let bit = word.trailing_zeros() as u8;
                word &= word - 1;
                self.send_scan(((word_idx as u8) << 6) | bit, true);
            }
        }
        for button in 0..5u32 {
            if (self.buttons & (1u8 << button)) != 0 {
                self.pointer_button(button, false);
            }
        }
        self.wheel_x = 0.0;
        self.wheel_y = 0.0;
        self.magnify_accum = 0.0;
    }
}

/// Thread-safe Win32 clipboard reader/writer.
#[derive(Default)]
pub struct WindowsClipboard {
    lock: Mutex<()>,
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: paired with OpenClipboard.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_clipboard_retry() -> Result<ClipboardGuard, String> {
    for attempt in 0..6 {
        // SAFETY: Win32 OpenClipboard with null owner (current task).
        if unsafe { OpenClipboard(None).is_ok() } {
            return Ok(ClipboardGuard);
        }
        if attempt < 5 {
            thread::sleep(Duration::from_millis(10));
        }
    }
    Err("could not open the Windows clipboard".to_owned())
}

fn is_concealed_clipboard() -> bool {
    let exclude = wide("ExcludeClipboardContentFromMonitorProcessing");
    let history = wide("CanIncludeInClipboardHistory");
    // SAFETY: queries registered clipboard formats while clipboard is open.
    unsafe {
        let fmt_exclude = RegisterClipboardFormatW(PCWSTR(exclude.as_ptr()));
        if fmt_exclude != 0 && IsClipboardFormatAvailable(fmt_exclude).is_ok() {
            return true;
        }
        let fmt_history = RegisterClipboardFormatW(PCWSTR(history.as_ptr()));
        if fmt_history != 0
            && IsClipboardFormatAvailable(fmt_history).is_ok()
            && let Ok(handle) = GetClipboardData(fmt_history)
        {
            let hglobal = HGLOBAL(handle.0);
            if GlobalSize(hglobal) >= std::mem::size_of::<u32>() {
                let ptr = GlobalLock(hglobal);
                if !ptr.is_null() {
                    let allowed = *(ptr.cast::<u32>());
                    let _ = GlobalUnlock(hglobal);
                    if allowed == 0 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn alloc_global(bytes: &[u8]) -> Result<HGLOBAL, String> {
    // SAFETY: allocates moveable HGLOBAL memory, copies `bytes`, unlocks it.
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes.len())
            .map_err(|e| format!("GlobalAlloc failed: {e}"))?;
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            let _ = GlobalFree(Some(mem));
            return Err("GlobalLock failed".to_owned());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(mem);
        Ok(mem)
    }
}

/// Formats an HTML fragment into Windows `CF_HTML` clipboard format.
pub(crate) fn format_cf_html(html: &str) -> String {
    const PREFIX: &str = "<!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment-->";
    let template = format!(
        "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\n",
        0, 0, 0, 0
    );
    let start_html = template.len();
    let start_fragment = start_html + PREFIX.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + SUFFIX.len();
    format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\n\
         StartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n\
         {PREFIX}{html}{SUFFIX}"
    )
}

impl WindowsClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn read_text(&self) -> Result<String, String> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _clip = open_clipboard_retry()?;
        if is_concealed_clipboard() {
            return Ok(String::new());
        }
        // SAFETY: clipboard is open; handle is owned by Windows and unlocked before return.
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
                return Ok(String::new());
            }
            let Ok(handle) = GetClipboardData(CF_UNICODETEXT) else {
                return Ok(String::new());
            };
            let hglobal = HGLOBAL(handle.0);
            let max_units = GlobalSize(hglobal) / std::mem::size_of::<u16>();
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                return Ok(String::new());
            }
            let slice = std::slice::from_raw_parts(ptr.cast::<u16>(), max_units);
            let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..len]);
            let _ = GlobalUnlock(hglobal);
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Err("clipboard text exceeds 2 MB limit".to_owned());
            }
            Ok(text)
        }
    }

    pub fn read_paths(&self) -> Vec<PathBuf> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let Ok(_clip) = open_clipboard_retry() else {
            return Vec::new();
        };
        if is_concealed_clipboard() {
            return Vec::new();
        }
        // SAFETY: queries CF_HDROP via DragQueryFileW while clipboard is open.
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP).is_err() {
                return Vec::new();
            }
            let Ok(handle) = GetClipboardData(CF_HDROP) else {
                return Vec::new();
            };
            let hdrop = HDROP(handle.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            let mut out = Vec::with_capacity((count as usize).min(64));
            for i in 0..count.min(64) {
                let len = DragQueryFileW(hdrop, i, None);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; (len as usize) + 1];
                let got = DragQueryFileW(hdrop, i, Some(&mut buf));
                if got > 0 {
                    out.push(PathBuf::from(String::from_utf16_lossy(
                        &buf[..got as usize],
                    )));
                }
            }
            out
        }
    }

    pub fn write_text(&self, text: &str) -> Result<(), String> {
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err("clipboard text exceeds 2 MB limit".to_owned());
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _clip = open_clipboard_retry()?;
        let utf16 = wide(text);
        let bytes = unsafe {
            std::slice::from_raw_parts(
                utf16.as_ptr().cast::<u8>(),
                utf16.len() * std::mem::size_of::<u16>(),
            )
        };
        let mem = alloc_global(bytes)?;
        // SAFETY: EmptyClipboard + SetClipboardData transfers ownership of `mem` on Ok.
        unsafe {
            EmptyClipboard().map_err(|e| {
                let _ = GlobalFree(Some(mem));
                format!("EmptyClipboard failed: {e}")
            })?;
            if let Err(e) = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem.0))) {
                let _ = GlobalFree(Some(mem));
                return Err(format!("SetClipboardData failed: {e}"));
            }
        }
        Ok(())
    }

    pub fn write_html(&self, html: &str, text: &str) -> Result<(), String> {
        if html.len() + text.len() > MAX_CLIPBOARD_BYTES {
            return Err("clipboard content exceeds 2 MB limit".to_owned());
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _clip = open_clipboard_retry()?;
        let fmt_name = wide("HTML Format");
        let cf_html = unsafe { RegisterClipboardFormatW(PCWSTR(fmt_name.as_ptr())) };
        let html_payload = format_cf_html(html);
        let mut html_bytes = html_payload.into_bytes();
        html_bytes.push(0);
        let utf16 = wide(text);
        let text_bytes = unsafe {
            std::slice::from_raw_parts(
                utf16.as_ptr().cast::<u8>(),
                utf16.len() * std::mem::size_of::<u16>(),
            )
        };
        let mem_text = alloc_global(text_bytes)?;
        let mem_html = if cf_html != 0 {
            Some(alloc_global(&html_bytes).inspect_err(|_| unsafe {
                let _ = GlobalFree(Some(mem_text));
            })?)
        } else {
            None
        };
        // SAFETY: transfers ownership of global handles to clipboard on success.
        unsafe {
            if let Err(e) = EmptyClipboard() {
                let _ = GlobalFree(Some(mem_text));
                if let Some(m) = mem_html {
                    let _ = GlobalFree(Some(m));
                }
                return Err(format!("EmptyClipboard failed: {e}"));
            }
            if let Err(e) = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem_text.0))) {
                let _ = GlobalFree(Some(mem_text));
                if let Some(m) = mem_html {
                    let _ = GlobalFree(Some(m));
                }
                return Err(format!("SetClipboardData failed: {e}"));
            }
            if let Some(m) = mem_html
                && SetClipboardData(cf_html, Some(HANDLE(m.0))).is_err()
            {
                let _ = GlobalFree(Some(m));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_w3c_codes_to_windows_scan_codes() {
        assert_eq!(scan_code("KeyA"), 0x1E);
        assert_eq!(scan_code("KeyZ"), 0x2C);
        assert_eq!(scan_code("Digit0"), 0x0B);
        assert_eq!(scan_code("Digit1"), 0x02);
        assert_eq!(scan_code("F1"), 0x3B);
        assert_eq!(scan_code("F12"), 0x58);
        assert_eq!(scan_code("ArrowUp"), 0xC8);
        assert_eq!(scan_code("MetaLeft"), 0xDB);
        assert_eq!(scan_code("ControlRight"), 0x9D);
        assert_eq!(scan_code("UnknownKey"), 0);
    }

    #[test]
    fn formats_valid_cf_html_header() {
        let formatted = format_cf_html("<b>hi</b>");
        assert!(formatted.starts_with("Version:0.9\r\nStartHTML:"));
        assert!(formatted.contains("<!--StartFragment--><b>hi</b><!--EndFragment-->"));
    }
}
