//! macOS input injection (CoreGraphics `CGEvent`) and clipboard
//! (`NSPasteboard`).

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;
use std::time::{Duration, Instant};

use goshview_media::{GesturePhase, InputSink, Modifiers};
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_foundation::{NSArray, NSString};

use crate::MAX_CLIPBOARD_BYTES;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type CGEventRef = *mut c_void;
type CGEventSourceRef = *const c_void;

// CGEventType constants
const CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
const CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
const CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
const CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
const CG_EVENT_MOUSE_MOVED: u32 = 5;
const CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
const CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
const CG_EVENT_KEY_DOWN: u32 = 10;
const CG_EVENT_KEY_UP: u32 = 11;
const CG_EVENT_FLAGS_CHANGED: u32 = 12;
const CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
const CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
const CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

// CGEventField constants
const CG_MOUSE_EVENT_NUMBER: u32 = 0;
const CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
const CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;

// CGEventTapLocation::kCGHIDEventTap
const CG_HID_EVENT_TAP: u32 = 0;

// CGScrollEventUnit::kCGScrollEventUnitPixel
const CG_SCROLL_UNIT_PIXEL: u32 = 0;

// CGEventFlags bits
const FLAG_SHIFT: u64 = 1 << 17;
const FLAG_CONTROL: u64 = 1 << 18;
const FLAG_ALTERNATE: u64 = 1 << 19;
const FLAG_COMMAND: u64 = 1 << 20;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: u32,
        mouse_cursor_position: CGPoint,
        mouse_button: u32,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: u16,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventKeyboardSetUnicodeString(
        event: CGEventRef,
        string_length: usize,
        unicode_string: *const u16,
    );
    fn CGEventSetType(event: CGEventRef, event_type: u32);
    fn CGEventSetFlags(event: CGEventRef, flags: u64);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
    fn CGEventPost(tap: u32, event: CGEventRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// Whether macOS Accessibility (input posting) permission is granted.
pub fn accessibility_granted() -> bool {
    // SAFETY: stateless permission query.
    unsafe { CGPreflightPostEventAccess() }
}

/// Maps a W3C `KeyboardEvent.code` to a macOS Carbon/CoreGraphics virtual `CGKeyCode`.
pub(crate) fn mac_key_code(code: &str) -> Option<u16> {
    Some(match code {
        "KeyA" => 0x00,
        "KeyS" => 0x01,
        "KeyD" => 0x02,
        "KeyF" => 0x03,
        "KeyH" => 0x04,
        "KeyG" => 0x05,
        "KeyZ" => 0x06,
        "KeyX" => 0x07,
        "KeyC" => 0x08,
        "KeyV" => 0x09,
        "IntlBackslash" => 0x0A,
        "KeyB" => 0x0B,
        "KeyQ" => 0x0C,
        "KeyW" => 0x0D,
        "KeyE" => 0x0E,
        "KeyR" => 0x0F,
        "KeyY" => 0x10,
        "KeyT" => 0x11,
        "Digit1" => 0x12,
        "Digit2" => 0x13,
        "Digit3" => 0x14,
        "Digit4" => 0x15,
        "Digit6" => 0x16,
        "Digit5" => 0x17,
        "Equal" => 0x18,
        "Digit9" => 0x19,
        "Digit7" => 0x1A,
        "Minus" => 0x1B,
        "Digit8" => 0x1C,
        "Digit0" => 0x1D,
        "BracketRight" => 0x1E,
        "KeyO" => 0x1F,
        "KeyU" => 0x20,
        "BracketLeft" => 0x21,
        "KeyI" => 0x22,
        "KeyP" => 0x23,
        "Enter" => 0x24,
        "KeyL" => 0x25,
        "KeyJ" => 0x26,
        "Quote" => 0x27,
        "KeyK" => 0x28,
        "Semicolon" => 0x29,
        "Backslash" | "IntlHash" => 0x2A,
        "Comma" => 0x2B,
        "Slash" => 0x2C,
        "KeyN" => 0x2D,
        "KeyM" => 0x2E,
        "Period" => 0x2F,
        "Tab" => 0x30,
        "Space" => 0x31,
        "Backquote" => 0x32,
        "Backspace" => 0x33,
        "Escape" => 0x35,
        "MetaRight" => 0x36,
        "MetaLeft" => 0x37,
        "ShiftLeft" => 0x38,
        "CapsLock" => 0x39,
        "AltLeft" => 0x3A,
        "ControlLeft" => 0x3B,
        "ShiftRight" => 0x3C,
        "AltRight" => 0x3D,
        "ControlRight" => 0x3E,
        "Fn" => 0x3F,
        "F17" => 0x40,
        "NumpadDecimal" => 0x41,
        "NumpadMultiply" => 0x43,
        "NumpadAdd" => 0x45,
        "NumLock" => 0x47,
        "AudioVolumeUp" => 0x48,
        "AudioVolumeDown" => 0x49,
        "AudioVolumeMute" => 0x4A,
        "NumpadDivide" => 0x4B,
        "NumpadEnter" => 0x4C,
        "NumpadSubtract" => 0x4E,
        "F18" => 0x4F,
        "F19" => 0x50,
        "NumpadEqual" => 0x51,
        "Numpad0" => 0x52,
        "Numpad1" => 0x53,
        "Numpad2" => 0x54,
        "Numpad3" => 0x55,
        "Numpad4" => 0x56,
        "Numpad5" => 0x57,
        "Numpad6" => 0x58,
        "Numpad7" => 0x59,
        "F20" => 0x5A,
        "Numpad8" => 0x5B,
        "Numpad9" => 0x5C,
        "IntlYen" => 0x5D,
        "IntlRo" => 0x5E,
        "NumpadComma" => 0x5F,
        "F5" => 0x60,
        "F6" => 0x61,
        "F7" => 0x62,
        "F3" => 0x63,
        "F8" => 0x64,
        "F9" => 0x65,
        "Lang2" | "NonConvert" => 0x66,
        "F11" => 0x67,
        "Lang1" | "KanaMode" | "Convert" => 0x68,
        "F13" => 0x69,
        "F16" => 0x6A,
        "F14" => 0x6B,
        "F10" => 0x6D,
        "ContextMenu" => 0x6E,
        "F12" => 0x6F,
        "F15" => 0x71,
        "Insert" | "Help" => 0x72,
        "Home" => 0x73,
        "PageUp" => 0x74,
        "Delete" => 0x75,
        "F4" => 0x76,
        "End" => 0x77,
        "F2" => 0x78,
        "PageDown" => 0x79,
        "F1" => 0x7A,
        "ArrowLeft" => 0x7B,
        "ArrowRight" => 0x7C,
        "ArrowDown" => 0x7D,
        "ArrowUp" => 0x7E,
        _ => return None,
    })
}

fn modifier_flag(key: u16) -> Option<u64> {
    Some(match key {
        0x3B => FLAG_CONTROL | 0x0000_0001,
        0x3E => FLAG_CONTROL | 0x0000_2000,
        0x38 => FLAG_SHIFT | 0x0000_0002,
        0x3C => FLAG_SHIFT | 0x0000_0004,
        0x3A => FLAG_ALTERNATE | 0x0000_0020,
        0x3D => FLAG_ALTERNATE | 0x0000_0040,
        0x37 => FLAG_COMMAND | 0x0000_0008,
        0x36 => FLAG_COMMAND | 0x0000_0010,
        _ => return None,
    })
}

fn display_bounds(display_id: Option<&str>) -> CGRect {
    let cg_id = display_id
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or_else(|| unsafe { CGMainDisplayID() });
    // SAFETY: CoreGraphics display bounds query.
    unsafe { CGDisplayBounds(cg_id) }
}

pub struct MacInput {
    bounds: CGRect,
    last_point: CGPoint,
    buttons_down: Vec<u32>,
    keys_down: Vec<u16>,
    last_click_button: Option<u32>,
    last_click_at: Option<Instant>,
    last_click_point: CGPoint,
    click_count: i64,
    event_number: i64,
}

impl MacInput {
    pub fn new(display_id: Option<&str>) -> Self {
        let bounds = display_bounds(display_id);
        let center = CGPoint {
            x: bounds.origin.x + bounds.size.width * 0.5,
            y: bounds.origin.y + bounds.size.height * 0.5,
        };
        Self {
            bounds,
            last_point: center,
            buttons_down: Vec::new(),
            keys_down: Vec::new(),
            last_click_button: None,
            last_click_at: None,
            last_click_point: center,
            click_count: 1,
            event_number: 1,
        }
    }

    pub fn set_display(&mut self, display_id: &str) {
        self.release_all();
        self.bounds = display_bounds(Some(display_id));
    }

    fn active_flags(&self, extra: Modifiers) -> u64 {
        let mut flags = 0u64;
        for &k in &self.keys_down {
            if let Some(f) = modifier_flag(k) {
                flags |= f;
            }
        }
        if extra.shift {
            flags |= FLAG_SHIFT;
        }
        if extra.ctrl {
            flags |= FLAG_CONTROL;
        }
        if extra.alt {
            flags |= FLAG_ALTERNATE;
        }
        if extra.meta {
            flags |= FLAG_COMMAND;
        }
        flags
    }

    fn post_mouse(&mut self, kind: u32, cg_button: u32, click_state: Option<i64>) {
        // SAFETY: creates, configures, posts, and releases a CGEvent.
        unsafe {
            let ev = CGEventCreateMouseEvent(ptr::null(), kind, self.last_point, cg_button);
            if ev.is_null() {
                return;
            }
            let flags = self.active_flags(Modifiers::default());
            CGEventSetFlags(ev, flags);
            CGEventSetIntegerValueField(ev, CG_MOUSE_EVENT_BUTTON_NUMBER, i64::from(cg_button));
            if let Some(clicks) = click_state {
                self.event_number += 1;
                CGEventSetIntegerValueField(ev, CG_MOUSE_EVENT_NUMBER, self.event_number);
                CGEventSetIntegerValueField(ev, CG_MOUSE_EVENT_CLICK_STATE, clicks);
            }
            CGEventPost(CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }
}

/// Maps protocol button index (0=left, 1=middle, 2=right, 3=back, 4=forward)
/// to CoreGraphics button number (0=left, 1=right, 2=middle, 3=x1, 4=x2).
fn cg_button_number(button: u32) -> Option<u32> {
    match button {
        0 => Some(0),
        1 => Some(2),
        2 => Some(1),
        3 => Some(3),
        4 => Some(4),
        _ => None,
    }
}

impl InputSink for MacInput {
    fn pointer_move(&mut self, x: f64, y: f64) {
        let nx = if x.is_finite() {
            x.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let ny = if y.is_finite() {
            y.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.last_point = CGPoint {
            x: self.bounds.origin.x + nx * self.bounds.size.width,
            y: self.bounds.origin.y + ny * self.bounds.size.height,
        };
        let (kind, btn) = match self.buttons_down.last().copied() {
            Some(0) => (CG_EVENT_LEFT_MOUSE_DRAGGED, 0),
            Some(1) => (CG_EVENT_RIGHT_MOUSE_DRAGGED, 1),
            Some(other) => (CG_EVENT_OTHER_MOUSE_DRAGGED, other),
            None => (CG_EVENT_MOUSE_MOVED, 0),
        };
        self.post_mouse(kind, btn, None);
    }

    fn pointer_button(&mut self, button: u32, down: bool) {
        let Some(cg_btn) = cg_button_number(button) else {
            return;
        };
        let kind = match (cg_btn, down) {
            (0, true) => CG_EVENT_LEFT_MOUSE_DOWN,
            (0, false) => CG_EVENT_LEFT_MOUSE_UP,
            (1, true) => CG_EVENT_RIGHT_MOUSE_DOWN,
            (1, false) => CG_EVENT_RIGHT_MOUSE_UP,
            (_, true) => CG_EVENT_OTHER_MOUSE_DOWN,
            (_, false) => CG_EVENT_OTHER_MOUSE_UP,
        };
        if down {
            let now = Instant::now();
            let close = self.last_click_button == Some(cg_btn)
                && self.last_click_at.is_some_and(|at| {
                    now.saturating_duration_since(at) <= Duration::from_millis(500)
                })
                && (self.last_point.x - self.last_click_point.x).abs() <= 4.0
                && (self.last_point.y - self.last_click_point.y).abs() <= 4.0;
            self.click_count = if close { (self.click_count % 3) + 1 } else { 1 };
            self.last_click_button = Some(cg_btn);
            self.last_click_at = Some(now);
            self.last_click_point = self.last_point;
            if !self.buttons_down.contains(&cg_btn) {
                self.buttons_down.push(cg_btn);
            }
            self.post_mouse(kind, cg_btn, Some(self.click_count));
        } else {
            self.buttons_down.retain(|&b| b != cg_btn);
            self.post_mouse(kind, cg_btn, Some(self.click_count));
        }
    }

    fn scroll(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let wy = (-dy).clamp(-2000.0, 2000.0).round() as i32;
        let wx = (-dx).clamp(-2000.0, 2000.0).round() as i32;
        if wy == 0 && wx == 0 {
            return;
        }
        // SAFETY: creates, posts, and releases a CGEvent scroll wheel event.
        unsafe {
            let ev =
                CGEventCreateScrollWheelEvent2(ptr::null(), CG_SCROLL_UNIT_PIXEL, 2, wy, wx, 0);
            if !ev.is_null() {
                CGEventSetFlags(ev, self.active_flags(Modifiers::default()));
                CGEventPost(CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
        }
    }

    fn key(&mut self, code: &str, down: bool, modifiers: Modifiers) {
        let Some(key_code) = mac_key_code(code) else {
            return;
        };
        if down {
            if !self.keys_down.contains(&key_code) {
                self.keys_down.push(key_code);
            }
        } else {
            self.keys_down.retain(|&k| k != key_code);
        }
        let flags = self.active_flags(modifiers);
        // SAFETY: creates, configures, posts, and releases a CGEvent keyboard event.
        unsafe {
            let ev = CGEventCreateKeyboardEvent(ptr::null(), key_code, down);
            if ev.is_null() {
                return;
            }
            if (0x36..=0x3F).contains(&key_code) {
                CGEventSetType(ev, CG_EVENT_FLAGS_CHANGED);
            } else {
                CGEventSetType(
                    ev,
                    if down {
                        CG_EVENT_KEY_DOWN
                    } else {
                        CG_EVENT_KEY_UP
                    },
                );
            }
            CGEventSetFlags(ev, flags);
            CGEventPost(CG_HID_EVENT_TAP, ev);
            CFRelease(ev);
        }
    }

    fn text(&mut self, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        if units.is_empty() {
            return;
        }
        for chunk in units.chunks(20) {
            // SAFETY: creates keyboard events with Unicode payload, posts, and releases.
            unsafe {
                for down in [true, false] {
                    let ev = CGEventCreateKeyboardEvent(ptr::null(), 0, down);
                    if !ev.is_null() {
                        CGEventKeyboardSetUnicodeString(ev, chunk.len(), chunk.as_ptr());
                        CGEventPost(CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
            }
        }
    }

    fn release_all(&mut self) {
        let keys = std::mem::take(&mut self.keys_down);
        for key_code in keys {
            // SAFETY: releases held virtual key with cleared flags.
            unsafe {
                let ev = CGEventCreateKeyboardEvent(ptr::null(), key_code, false);
                if !ev.is_null() {
                    if (0x36..=0x3F).contains(&key_code) {
                        CGEventSetType(ev, CG_EVENT_FLAGS_CHANGED);
                    }
                    CGEventSetFlags(ev, 0);
                    CGEventPost(CG_HID_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            }
        }
        let buttons = std::mem::take(&mut self.buttons_down);
        for cg_btn in buttons {
            let up = match cg_btn {
                0 => CG_EVENT_LEFT_MOUSE_UP,
                1 => CG_EVENT_RIGHT_MOUSE_UP,
                _ => CG_EVENT_OTHER_MOUSE_UP,
            };
            self.post_mouse(up, cg_btn, Some(1));
        }
    }
}

/// macOS `NSPasteboard.generalPasteboard` clipboard reader/writer.
#[derive(Default)]
pub struct MacClipboard;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

impl MacClipboard {
    pub fn new() -> Self {
        Self
    }

    fn general() -> Result<Retained<AnyObject>, String> {
        let cls = AnyClass::get(c"NSPasteboard")
            .ok_or_else(|| "NSPasteboard is unavailable".to_owned())?;
        // SAFETY: `+[NSPasteboard generalPasteboard]`
        let pb: Option<Retained<AnyObject>> = unsafe { msg_send![cls, generalPasteboard] };
        pb.ok_or_else(|| "NSPasteboard.generalPasteboard returned nil".to_owned())
    }

    fn is_concealed(pb: &AnyObject) -> bool {
        // SAFETY: `-[NSPasteboard types]` returns `NSArray<NSString *> *`.
        let types: Option<Retained<NSArray<NSString>>> = unsafe { msg_send![pb, types] };
        let Some(types) = types else {
            return false;
        };
        for i in 0..types.count() {
            let s = types.objectAtIndex(i).to_string();
            if s == "org.nspasteboard.ConcealedType" || s == "org.nspasteboard.TransientType" {
                return true;
            }
        }
        false
    }

    pub fn read_text(&self) -> Result<String, String> {
        let pb = Self::general()?;
        if Self::is_concealed(&pb) {
            return Ok(String::new());
        }
        let kind = NSString::from_str("public.utf8-plain-text");
        // SAFETY: `-[NSPasteboard stringForType:]`
        let text: Option<Retained<NSString>> = unsafe { msg_send![&*pb, stringForType: &*kind] };
        let Some(text) = text else {
            return Ok(String::new());
        };
        let out = text.to_string();
        if out.len() > MAX_CLIPBOARD_BYTES {
            return Err("clipboard text exceeds 2 MB limit".to_owned());
        }
        Ok(out)
    }

    pub fn read_paths(&self) -> Vec<PathBuf> {
        let Ok(pb) = Self::general() else {
            return Vec::new();
        };
        if Self::is_concealed(&pb) {
            return Vec::new();
        }
        let kind = NSString::from_str("public.file-url");
        // SAFETY: read pasteboard items and extract `public.file-url` strings.
        let items: Option<Retained<NSArray<AnyObject>>> =
            unsafe { msg_send![&*pb, pasteboardItems] };
        let Some(items) = items else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        for i in 0..items.count().min(64) {
            let item = items.objectAtIndex(i);
            let url_str: Option<Retained<NSString>> =
                unsafe { msg_send![&*item, stringForType: &*kind] };
            let Some(url_str) = url_str else {
                continue;
            };
            let nsurl_cls = match AnyClass::get(c"NSURL") {
                Some(cls) => cls,
                None => break,
            };
            let url: Option<Retained<AnyObject>> =
                unsafe { msg_send![nsurl_cls, URLWithString: &*url_str] };
            let Some(url) = url else {
                continue;
            };
            let is_file: Bool = unsafe { msg_send![&*url, isFileURL] };
            if !is_file.as_bool() {
                continue;
            }
            let path: Option<Retained<NSString>> = unsafe { msg_send![&*url, path] };
            if let Some(path) = path {
                paths.push(PathBuf::from(path.to_string()));
            }
        }
        paths
    }

    pub fn write_text(&self, text: &str) -> Result<(), String> {
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err("clipboard text exceeds 2 MB limit".to_owned());
        }
        let pb = Self::general()?;
        let kind = NSString::from_str("public.utf8-plain-text");
        let value = NSString::from_str(text);
        // SAFETY: clears pasteboard and sets UTF-8 plain text string.
        unsafe {
            let _: isize = msg_send![&*pb, clearContents];
            let ok: Bool = msg_send![&*pb, setString: &*value, forType: &*kind];
            if !ok.as_bool() {
                return Err("NSPasteboard setString failed".to_owned());
            }
        }
        Ok(())
    }

    pub fn write_html(&self, html: &str, text: &str) -> Result<(), String> {
        if html.len() + text.len() > MAX_CLIPBOARD_BYTES {
            return Err("clipboard content exceeds 2 MB limit".to_owned());
        }
        let pb = Self::general()?;
        let html_kind = NSString::from_str("public.html");
        let text_kind = NSString::from_str("public.utf8-plain-text");
        let html_val = NSString::from_str(html);
        let text_val = NSString::from_str(text);
        // SAFETY: clears pasteboard and sets HTML + plain text strings.
        unsafe {
            let _: isize = msg_send![&*pb, clearContents];
            if !html.is_empty() {
                let _: Bool = msg_send![&*pb, setString: &*html_val, forType: &*html_kind];
            }
            if !text.is_empty() || html.is_empty() {
                let _: Bool = msg_send![&*pb, setString: &*text_val, forType: &*text_kind];
            }
        }
        Ok(())
    }
}
