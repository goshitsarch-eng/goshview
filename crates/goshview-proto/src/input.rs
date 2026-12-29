//! Data channel messages.
//!
//! The viewer opens two channels. [`INPUT_CHANNEL`] is reliable and ordered and
//! carries everything, in both directions. [`MOUSE_CHANNEL`] is unordered and
//! never resends; a viewer puts pointer motion with no button held on it, and
//! numbers every pointer message so the host can drop motion that arrives late.
//!
//! The formats are TailRemote's: an opcode byte followed by little-endian
//! fields, or, for a few notifications, a short text string. Each message type
//! has an `encode` that produces what goes on the wire and a `decode` that
//! accepts exactly what TailRemote's receiver accepts.

use serde::{Deserialize, Serialize};

/// Label of the reliable, ordered channel.
pub const INPUT_CHANNEL: &str = "input";
/// Label of the unreliable channel for pointer motion.
pub const MOUSE_CHANNEL: &str = "mouse";

/// The longest clipboard text, in bytes, a host puts in a message. For longer
/// text it sends [`HostMessage::ClipboardTextFetch`] and the viewer reads it
/// over HTTP.
pub const MAX_CLIPBOARD_TEXT: usize = 65536;
/// The most files a [`HostMessage::ClipboardFiles`] lists.
pub const MAX_CLIPBOARD_FILES: usize = 32;
/// The longest [`ViewerMessage::Text`], in bytes of UTF-8.
pub const MAX_TEXT: usize = 0xffff;
/// The longest [`ViewerMessage::Key`] code, in bytes.
pub const MAX_KEY_CODE: usize = 255;

/// The pointer shapes a host names, as CSS cursor keywords.
pub const CURSOR_SHAPES: [&str; 15] = [
    "default",
    "none",
    "text",
    "pointer",
    "ew-resize",
    "ns-resize",
    "nwse-resize",
    "nesw-resize",
    "move",
    "wait",
    "progress",
    "crosshair",
    "not-allowed",
    "grab",
    "grabbing",
];

/// Viewer to host opcodes.
mod op {
    pub const POINTER_MOVE: u8 = 0x01;
    pub const POINTER_DOWN: u8 = 0x02;
    pub const POINTER_UP: u8 = 0x03;
    pub const WHEEL: u8 = 0x04;
    pub const KEY_DOWN: u8 = 0x05;
    pub const KEY_UP: u8 = 0x06;
    pub const TEXT: u8 = 0x07;
    pub const MAGNIFY: u8 = 0x08;
    pub const STYLUS: u8 = 0x09;

    pub const CURSOR_EMBEDDED: u8 = 0x10;
    pub const CURSOR_SHAPE: u8 = 0x11;
    pub const CLIPBOARD_TEXT: u8 = 0x12;
    pub const CLIPBOARD_FILES: u8 = 0x13;
    pub const SAS_RESULT: u8 = 0x14;
    pub const CLIPBOARD_RICH: u8 = 0x15;
    pub const HOST_UPDATE: u8 = 0x16;
    pub const TEXT_FOCUS: u8 = 0x17;
}

const REQUEST_KEYFRAME: &str = "request-keyframe";
const VIDEO_READY: &str = "video-ready";
const SECURE_ATTENTION: &str = "sas";
const DISPLAY_CONFIGURATION_CHANGED: &str = "display-configuration-changed";
const SESSION_LOCKED: &str = "session-locked";
const SESSION_REPLACED: &str = "session-replaced";
const DIRECTION_SWITCHED: &str = "direction-switched";

/// One data channel message as it is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    /// Whether to send it as a binary message rather than a string.
    pub binary: bool,
    pub data: Vec<u8>,
}

impl Payload {
    fn binary(data: Vec<u8>) -> Self {
        Self { binary: true, data }
    }

    fn text(text: &str) -> Self {
        Self {
            binary: false,
            data: text.as_bytes().to_vec(),
        }
    }
}

/// The modifier byte of an input message. Bits other than the named ones are
/// carried unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModifierBits(pub u8);

impl ModifierBits {
    pub const SHIFT: u8 = 1 << 0;
    pub const CTRL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const META: u8 = 1 << 3;
    /// Caps Lock is on at the viewer. The host does not act on this.
    pub const CAPS_LOCK: u8 = 1 << 4;

    pub fn shift(self) -> bool {
        self.0 & Self::SHIFT != 0
    }

    pub fn ctrl(self) -> bool {
        self.0 & Self::CTRL != 0
    }

    pub fn alt(self) -> bool {
        self.0 & Self::ALT != 0
    }

    pub fn meta(self) -> bool {
        self.0 & Self::META != 0
    }
}

/// A point on the captured display. Each axis runs from 0 (left, top) to
/// 65535 (right, bottom).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub x: u16,
    pub y: u16,
}

impl Position {
    /// From fractions of the display's width and height. Values outside 0 to 1
    /// are clamped.
    pub fn from_normalized(x: f64, y: f64) -> Self {
        // A NaN survives the clamp and becomes 0 in the cast.
        let scale = |n: f64| (n.clamp(0.0, 1.0) * 65535.0).round() as u16;
        Self {
            x: scale(x),
            y: scale(y),
        }
    }

    pub fn normalized(self) -> (f64, f64) {
        (f64::from(self.x) / 65535.0, f64::from(self.y) / 65535.0)
    }
}

/// How far a pinch gesture has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MagnifyPhase {
    Begin,
    Change,
    End,
}

/// What a pen is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StylusPhase {
    /// Near the surface but not touching it.
    Hover,
    /// Touching the surface.
    Down,
    /// Moving, touching or not as before.
    Move,
    /// Lifted from the surface.
    Up,
}

/// One pen sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stylus {
    pub phase: StylusPhase,
    /// The side button is held.
    pub barrel: bool,
    pub eraser: bool,
    /// The tilt is meaningful while hovering.
    pub has_hover_tilt: bool,
    pub has_roll: bool,
    pub position: Position,
    pub pressure: u16,
    /// Degrees from vertical.
    pub tilt_x: i16,
    pub tilt_y: i16,
    pub azimuth: u16,
    pub roll: u16,
    /// Orders samples; 0 means unnumbered.
    pub seq: u32,
}

/// A message from the viewer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ViewerMessage {
    PointerMove {
        modifiers: ModifierBits,
        position: Position,
        /// Orders pointer messages; 0 means unnumbered.
        seq: u32,
    },
    PointerButton {
        down: bool,
        modifiers: ModifierBits,
        /// As in the DOM's `MouseEvent.button`: 0 left, 1 middle, 2 right,
        /// 3 back, 4 forward.
        button: u8,
        position: Position,
        seq: u32,
    },
    Wheel {
        modifiers: ModifierBits,
        /// The distances are in pixels.
        pixels: bool,
        position: Option<Position>,
        /// Positive scrolls right.
        dx: f32,
        /// Positive scrolls down.
        dy: f32,
    },
    Key {
        down: bool,
        modifiers: ModifierBits,
        /// The key is auto-repeating.
        repeat: bool,
        /// A W3C `KeyboardEvent.code`, such as `KeyA` or `ShiftLeft`.
        code: String,
    },
    /// Text to type whatever the host's keyboard layout is.
    Text {
        text: String,
    },
    Magnify {
        phase: MagnifyPhase,
        position: Option<Position>,
        /// Change in scale since the last message, 0 for none.
        amount: f32,
    },
    Stylus(Stylus),
    /// The viewer cannot show a picture without a new keyframe.
    RequestKeyframe,
    /// The viewer has shown its first frame.
    VideoReady,
    /// Ctrl+Alt+Del, which only Windows hosts act on.
    SecureAttention,
}

impl ViewerMessage {
    /// The message as sent, or `None` if it does not fit the wire format: an
    /// empty or over-long key code or text.
    pub fn encode(&self) -> Option<Payload> {
        let mut out = Vec::new();
        match *self {
            Self::PointerMove {
                modifiers,
                position,
                seq,
            } => {
                out.extend([op::POINTER_MOVE, modifiers.0]);
                put_position(&mut out, Some(position));
                out.extend(seq.to_le_bytes());
            }
            Self::PointerButton {
                down,
                modifiers,
                button,
                position,
                seq,
            } => {
                let opcode = if down {
                    op::POINTER_DOWN
                } else {
                    op::POINTER_UP
                };
                out.extend([opcode, modifiers.0, button]);
                put_position(&mut out, Some(position));
                out.extend(seq.to_le_bytes());
            }
            Self::Wheel {
                modifiers,
                pixels,
                position,
                dx,
                dy,
            } => {
                let flags = u8::from(pixels) | (u8::from(position.is_some()) << 1);
                out.extend([op::WHEEL, modifiers.0, flags]);
                put_position(&mut out, position);
                out.extend(dx.to_le_bytes());
                out.extend(dy.to_le_bytes());
            }
            Self::Key {
                down,
                modifiers,
                repeat,
                ref code,
            } => {
                let len = u8::try_from(code.len()).ok().filter(|&len| len > 0)?;
                let opcode = if down { op::KEY_DOWN } else { op::KEY_UP };
                out.extend([opcode, modifiers.0, u8::from(repeat), len]);
                out.extend(code.as_bytes());
            }
            Self::Text { ref text } => {
                let len = u16::try_from(text.len()).ok().filter(|&len| len > 0)?;
                out.push(op::TEXT);
                out.extend(len.to_le_bytes());
                out.extend(text.as_bytes());
            }
            Self::Magnify {
                phase,
                position,
                amount,
            } => {
                out.extend([op::MAGNIFY, phase as u8, u8::from(position.is_some())]);
                put_position(&mut out, position);
                out.extend(amount.to_le_bytes());
            }
            Self::Stylus(pen) => {
                let flags = pen.phase as u8
                    | (u8::from(pen.barrel) << 2)
                    | (u8::from(pen.eraser) << 3)
                    | (u8::from(pen.has_hover_tilt) << 4)
                    | (u8::from(pen.has_roll) << 5);
                out.extend([op::STYLUS, flags]);
                put_position(&mut out, Some(pen.position));
                out.extend(pen.pressure.to_le_bytes());
                out.extend(pen.tilt_x.to_le_bytes());
                out.extend(pen.tilt_y.to_le_bytes());
                out.extend(pen.azimuth.to_le_bytes());
                out.extend(pen.roll.to_le_bytes());
                out.extend(pen.seq.to_le_bytes());
            }
            Self::RequestKeyframe => return Some(Payload::text(REQUEST_KEYFRAME)),
            Self::VideoReady => return Some(Payload::text(VIDEO_READY)),
            Self::SecureAttention => return Some(Payload::text(SECURE_ATTENTION)),
        }
        Some(Payload::binary(out))
    }

    /// Reads a message, as a string or binary. `None` for anything the host
    /// ignores: unknown opcodes, wrong lengths, and text or a key code with
    /// nothing in it.
    pub fn decode(data: &[u8]) -> Option<Self> {
        let (&opcode, rest) = data.split_first()?;
        let mut r = Reader(rest);
        match (opcode, data.len()) {
            (op::POINTER_MOVE, 10) => Some(Self::PointerMove {
                modifiers: ModifierBits(r.u8()?),
                position: r.position()?,
                seq: r.u32()?,
            }),
            (op::POINTER_DOWN | op::POINTER_UP, 11) => Some(Self::PointerButton {
                down: opcode == op::POINTER_DOWN,
                modifiers: ModifierBits(r.u8()?),
                button: r.u8()?,
                position: r.position()?,
                seq: r.u32()?,
            }),
            (op::WHEEL, 15) => {
                let modifiers = ModifierBits(r.u8()?);
                let flags = r.u8()?;
                let position = r.position()?;
                Some(Self::Wheel {
                    modifiers,
                    pixels: flags & 1 != 0,
                    position: (flags & 2 != 0).then_some(position),
                    dx: r.f32()?,
                    dy: r.f32()?,
                })
            }
            (op::KEY_DOWN | op::KEY_UP, 5..) => {
                let modifiers = ModifierBits(r.u8()?);
                let repeat = r.u8()? != 0;
                let len = r.u8()?;
                let code = std::str::from_utf8(r.bytes(len.into())?).ok()?;
                (!code.is_empty()).then(|| Self::Key {
                    down: opcode == op::KEY_DOWN,
                    modifiers,
                    repeat,
                    code: code.to_owned(),
                })
            }
            (op::TEXT, 3..) => {
                let len = r.u16()?;
                let bytes = r.bytes(len.into())?;
                // Invalid UTF-8 and NULs are dropped, not replaced.
                let text: String = bytes
                    .utf8_chunks()
                    .flat_map(|chunk| chunk.valid().chars())
                    .filter(|&c| c != '\0')
                    .collect();
                (!text.is_empty()).then_some(Self::Text { text })
            }
            (op::MAGNIFY, 11) => {
                let phase = match r.u8()? {
                    0 => MagnifyPhase::Begin,
                    1 => MagnifyPhase::Change,
                    2 => MagnifyPhase::End,
                    _ => return None,
                };
                let has_position = r.u8()? & 1 != 0;
                let position = r.position()?;
                Some(Self::Magnify {
                    phase,
                    position: has_position.then_some(position),
                    amount: r.f32()?,
                })
            }
            (op::STYLUS, 20) => {
                let flags = r.u8()?;
                let phase = match flags & 3 {
                    0 => StylusPhase::Hover,
                    1 => StylusPhase::Down,
                    2 => StylusPhase::Move,
                    _ => StylusPhase::Up,
                };
                Some(Self::Stylus(Stylus {
                    phase,
                    barrel: flags & 0x04 != 0,
                    eraser: flags & 0x08 != 0,
                    has_hover_tilt: flags & 0x10 != 0,
                    has_roll: flags & 0x20 != 0,
                    position: r.position()?,
                    pressure: r.u16()?,
                    tilt_x: r.u16()? as i16,
                    tilt_y: r.u16()? as i16,
                    azimuth: r.u16()?,
                    roll: r.u16()?,
                    seq: r.u32()?,
                }))
            }
            _ => match std::str::from_utf8(data).ok()? {
                REQUEST_KEYFRAME => Some(Self::RequestKeyframe),
                VIDEO_READY => Some(Self::VideoReady),
                SECURE_ATTENTION => Some(Self::SecureAttention),
                _ => None,
            },
        }
    }
}

/// A file on the host's clipboard, downloadable over HTTP with its token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFile {
    pub size: u64,
    pub token: String,
    pub name: String,
}

/// Where the host's self-update has got to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    Available,
    Downloading,
    Verifying,
    Installing,
    Error,
}

impl UpdateState {
    /// In wire order.
    const ALL: [Self; 7] = [
        Self::Idle,
        Self::Checking,
        Self::Available,
        Self::Downloading,
        Self::Verifying,
        Self::Installing,
        Self::Error,
    ];
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostUpdate {
    pub state: UpdateState,
    /// Percent, 0 to 100, if known.
    pub progress: Option<u8>,
    /// The version offered; empty if none.
    pub available: String,
    /// Empty if nothing went wrong.
    pub error: String,
    /// Release notes; may be empty.
    pub notes: String,
}

/// The field that has the host's keyboard focus, so a viewer can bring up a
/// keyboard and keep the field in view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextFocus {
    pub editable: bool,
    pub password: bool,
    /// The field's centre, if the host knows it.
    pub position: Option<Position>,
}

/// A message from the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum HostMessage {
    /// Whether the video already has the pointer drawn into it.
    CursorEmbedded {
        embedded: bool,
    },
    /// The host pointer's shape, one of [`CURSOR_SHAPES`].
    CursorShape {
        cursor: String,
    },
    /// What the host's clipboard now holds.
    ClipboardText {
        text: String,
    },
    /// The host's clipboard holds text too long to send here.
    ClipboardTextFetch,
    ClipboardFiles {
        files: Vec<ClipboardFile>,
    },
    /// The host's clipboard holds something that is neither text nor files, or
    /// nothing.
    ClipboardRich,
    /// Whether Ctrl+Alt+Del could be delivered.
    SasResult {
        ok: bool,
    },
    HostUpdate(HostUpdate),
    TextFocus(TextFocus),
    DisplayConfigurationChanged,
    SessionLocked,
    SessionReplaced,
    DirectionSwitched,
}

impl HostMessage {
    /// What a host sends when its clipboard holds `text`.
    pub fn for_clipboard_text(text: &str) -> Self {
        match text.len() {
            0 => Self::ClipboardRich,
            1..=MAX_CLIPBOARD_TEXT => Self::ClipboardText {
                text: text.to_owned(),
            },
            _ => Self::ClipboardTextFetch,
        }
    }

    /// The message as sent, or `None` if it does not fit the wire format: a
    /// string too long for its length field, or an empty file list. Clipboard
    /// text over [`MAX_CLIPBOARD_TEXT`] is sent as a request to fetch it, and
    /// files past [`MAX_CLIPBOARD_FILES`] are left out.
    pub fn encode(&self) -> Option<Payload> {
        let mut out = Vec::new();
        match self {
            Self::CursorEmbedded { embedded } => {
                out.extend([op::CURSOR_EMBEDDED, u8::from(*embedded)]);
            }
            Self::CursorShape { cursor } => {
                out.extend([op::CURSOR_SHAPE, u8::try_from(cursor.len()).ok()?]);
                out.extend(cursor.as_bytes());
            }
            Self::ClipboardText { text } if text.len() <= MAX_CLIPBOARD_TEXT => {
                out.extend([op::CLIPBOARD_TEXT, 0]);
                out.extend((text.len() as u32).to_le_bytes());
                out.extend(text.as_bytes());
            }
            Self::ClipboardText { .. } | Self::ClipboardTextFetch => {
                out.extend([op::CLIPBOARD_TEXT, 1, 0, 0, 0, 0]);
            }
            Self::ClipboardFiles { files } => {
                let files = &files[..files.len().min(MAX_CLIPBOARD_FILES)];
                if files.is_empty() {
                    return None;
                }
                out.push(op::CLIPBOARD_FILES);
                out.extend((files.len() as u16).to_le_bytes());
                for file in files {
                    out.extend(file.size.to_le_bytes());
                    put_string(&mut out, &file.token)?;
                    put_string(&mut out, &file.name)?;
                }
            }
            Self::SasResult { ok } => out.extend([op::SAS_RESULT, u8::from(*ok)]),
            Self::ClipboardRich => out.push(op::CLIPBOARD_RICH),
            Self::HostUpdate(update) => {
                let progress = update.progress.map_or(255, |percent| percent.min(100));
                out.extend([op::HOST_UPDATE, update.state as u8, progress]);
                put_string(&mut out, &update.available)?;
                put_string(&mut out, &update.error)?;
                put_string(&mut out, &update.notes)?;
            }
            Self::TextFocus(focus) => {
                let mut flags = match (focus.editable, focus.password) {
                    (_, true) => 3,
                    (true, false) => 1,
                    (false, false) => 0,
                };
                flags |= u8::from(focus.position.is_some()) << 2;
                out.extend([op::TEXT_FOCUS, flags]);
                put_position(&mut out, focus.position);
            }
            Self::DisplayConfigurationChanged => {
                return Some(Payload::text(DISPLAY_CONFIGURATION_CHANGED));
            }
            Self::SessionLocked => return Some(Payload::text(SESSION_LOCKED)),
            Self::SessionReplaced => return Some(Payload::text(SESSION_REPLACED)),
            Self::DirectionSwitched => return Some(Payload::text(DIRECTION_SWITCHED)),
        }
        Some(Payload::binary(out))
    }

    /// Reads a message, as a string or binary. `None` if it is not one.
    pub fn decode(data: &[u8]) -> Option<Self> {
        let (&opcode, rest) = data.split_first()?;
        let mut r = Reader(rest);
        match opcode {
            op::CURSOR_EMBEDDED => Some(Self::CursorEmbedded {
                embedded: r.u8()? != 0,
            }),
            op::CURSOR_SHAPE => {
                let len = r.u8()?;
                Some(Self::CursorShape {
                    cursor: r.string(len.into())?,
                })
            }
            op::CLIPBOARD_TEXT => {
                let flags = r.u8()?;
                let len = r.u32()?;
                if flags & 1 != 0 {
                    return Some(Self::ClipboardTextFetch);
                }
                Some(Self::ClipboardText {
                    text: r.string(usize::try_from(len).ok()?)?,
                })
            }
            op::CLIPBOARD_FILES => {
                let count = usize::from(r.u16()?).min(MAX_CLIPBOARD_FILES);
                let files = (0..count)
                    .map(|_| {
                        Some(ClipboardFile {
                            size: r.u64()?,
                            token: r.prefixed_string()?,
                            name: r.prefixed_string()?,
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                (!files.is_empty()).then_some(Self::ClipboardFiles { files })
            }
            op::SAS_RESULT => Some(Self::SasResult { ok: r.u8()? != 0 }),
            op::CLIPBOARD_RICH => Some(Self::ClipboardRich),
            op::HOST_UPDATE => {
                let state = *UpdateState::ALL.get(usize::from(r.u8()?))?;
                let progress = match r.u8()? {
                    percent @ 0..=100 => Some(percent),
                    255 => None,
                    _ => return None,
                };
                Some(Self::HostUpdate(HostUpdate {
                    state,
                    progress,
                    available: r.prefixed_string()?,
                    error: r.prefixed_string()?,
                    notes: r.prefixed_string()?,
                }))
            }
            op::TEXT_FOCUS => {
                let flags = r.u8()?;
                let position = r.position()?;
                Some(Self::TextFocus(TextFocus {
                    editable: flags & 1 != 0,
                    password: flags & 2 != 0,
                    position: (flags & 4 != 0).then_some(position),
                }))
            }
            _ => match std::str::from_utf8(data).ok()? {
                DISPLAY_CONFIGURATION_CHANGED => Some(Self::DisplayConfigurationChanged),
                SESSION_LOCKED => Some(Self::SessionLocked),
                SESSION_REPLACED => Some(Self::SessionReplaced),
                DIRECTION_SWITCHED => Some(Self::DirectionSwitched),
                _ => None,
            },
        }
    }
}

/// An absent position is written as zeros.
fn put_position(out: &mut Vec<u8>, position: Option<Position>) {
    let position = position.unwrap_or_default();
    out.extend(position.x.to_le_bytes());
    out.extend(position.y.to_le_bytes());
}

/// A string behind a 16-bit length.
fn put_string(out: &mut Vec<u8>, text: &str) -> Option<()> {
    out.extend(u16::try_from(text.len()).ok()?.to_le_bytes());
    out.extend(text.as_bytes());
    Some(())
}

/// Takes little-endian fields off the front of a message.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, tail) = self.0.split_first_chunk()?;
        self.0 = tail;
        Some(*head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.array().map(u8::from_le_bytes)
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn f32(&mut self) -> Option<f32> {
        self.array().map(f32::from_le_bytes)
    }

    fn position(&mut self) -> Option<Position> {
        Some(Position {
            x: self.u16()?,
            y: self.u16()?,
        })
    }

    /// Invalid UTF-8 is replaced, as the browser's `TextDecoder` does.
    fn string(&mut self, len: usize) -> Option<String> {
        self.bytes(len)
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
    }

    fn prefixed_string(&mut self) -> Option<String> {
        let len = self.u16()?;
        self.string(len.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    fn at(x: u16, y: u16) -> Position {
        Position { x, y }
    }

    /// Bytes `web/input-sender.js` sent, captured by running it under Node, for
    /// the events these values describe.
    #[test]
    fn matches_the_web_encoder() {
        let cases = [
            (
                "01050080ffff01000000",
                ViewerMessage::PointerMove {
                    modifiers: ModifierBits(5),
                    position: Position::from_normalized(0.5, 1.0),
                    seq: 1,
                },
            ),
            (
                "0212020040ffbf02000000",
                ViewerMessage::PointerButton {
                    down: true,
                    modifiers: ModifierBits(18),
                    button: 2,
                    position: Position::from_normalized(0.25, 0.75),
                    seq: 2,
                },
            ),
            (
                "0300040000ffff03000000",
                ViewerMessage::PointerButton {
                    down: false,
                    modifiers: ModifierBits(0),
                    button: 4,
                    position: Position::from_normalized(-1.0, 2.0),
                    seq: 3,
                },
            ),
            (
                "04020300800080000048c10000f042",
                ViewerMessage::Wheel {
                    modifiers: ModifierBits(2),
                    pixels: true,
                    position: Some(Position::from_normalized(0.5, 0.5)),
                    dx: -12.5,
                    dy: 120.0,
                },
            ),
            (
                "0400000000000000000000000040c0",
                ViewerMessage::Wheel {
                    modifiers: ModifierBits(0),
                    pixels: false,
                    position: None,
                    dx: 0.0,
                    dy: -3.0,
                },
            ),
            (
                "050101044b657941",
                ViewerMessage::Key {
                    down: true,
                    modifiers: ModifierBits(1),
                    repeat: true,
                    code: "KeyA".into(),
                },
            ),
            (
                "0610000953686966744c656674",
                ViewerMessage::Key {
                    down: false,
                    modifiers: ModifierBits(16),
                    repeat: false,
                    code: "ShiftLeft".into(),
                },
            ),
            (
                "070e00686920c3a920e4b89620f09f9a80",
                ViewerMessage::Text {
                    text: "hi é 世 🚀".into(),
                },
            ),
            (
                "080101008000400000803e",
                ViewerMessage::Magnify {
                    phase: MagnifyPhase::Change,
                    position: Some(Position::from_normalized(0.5, 0.25)),
                    amount: 0.25,
                },
            ),
            (
                "0802000000000000000000",
                ViewerMessage::Magnify {
                    phase: MagnifyPhase::End,
                    position: None,
                    amount: 0.0,
                },
            ),
        ];
        for (hex, message) in cases {
            let wire = bytes(hex);
            assert_eq!(ViewerMessage::decode(&wire), Some(message.clone()), "{hex}");
            assert_eq!(message.encode(), Some(Payload::binary(wire)), "{hex}");
        }
        assert_eq!(
            ViewerMessage::SecureAttention.encode(),
            Some(Payload::text("sas"))
        );
    }

    /// The cases of `linux/tests/test_host_media_wire.c`.
    #[test]
    fn accepts_what_the_c_host_accepts() {
        let text = |wire: &[u8]| match ViewerMessage::decode(wire) {
            Some(ViewerMessage::Text { text }) => Some(text),
            _ => None,
        };
        let mut wire = vec![7, 12, 0];
        wire.extend("hello 世界".as_bytes());
        assert_eq!(text(&wire).as_deref(), Some("hello 世界"));

        let mut big = vec![7, 0x58, 0x02];
        big.extend([b'A'; 600]);
        assert_eq!(text(&big), Some("A".repeat(600)));

        assert_eq!(text(&[7, 3, 0, b'A', 0, b'B']).as_deref(), Some("AB"));
        assert_eq!(text(&[7, 10, 0, b'a', b'b']), None);
        // Bad UTF-8 is skipped; a text of nothing but that is no text.
        assert_eq!(
            text(&[7, 4, 0, b'a', 0xff, 0xc3, b'b']).as_deref(),
            Some("ab")
        );
        assert_eq!(text(&[7, 2, 0, 0, 0xff]), None);

        let mut magnify = vec![8, 2, 0, 0, 0x80, 0xff, 0xff];
        magnify.extend(f32::NAN.to_le_bytes());
        let Some(ViewerMessage::Magnify {
            phase: MagnifyPhase::End,
            position: None,
            amount,
        }) = ViewerMessage::decode(&magnify)
        else {
            panic!("not the end of a pinch");
        };
        assert!(amount.is_nan());
        magnify[1] = 3;
        assert_eq!(ViewerMessage::decode(&magnify), None);

        for legacy in [
            r#"{"type":"pointer","action":"down","x":0.5,"y":0.5,"button":0}"#,
            r#"{"type":"key","action":"down","code":"KeyA","modifiers":0}"#,
            r#"{"type":"text","text":"legacy"}"#,
            r#"{"type":"magnify","phase":"begin","amount":0.1}"#,
        ] {
            assert_eq!(ViewerMessage::decode(legacy.as_bytes()), None, "{legacy}");
        }
        assert_eq!(
            ViewerMessage::decode(b"request-keyframe"),
            Some(ViewerMessage::RequestKeyframe)
        );
        assert_eq!(
            ViewerMessage::decode(b"video-ready"),
            Some(ViewerMessage::VideoReady)
        );
    }

    #[test]
    fn rejects_wrong_lengths() {
        assert_eq!(ViewerMessage::decode(&[]), None);
        for (opcode, len) in [(1, 10), (2, 11), (3, 11), (4, 15), (8, 11), (9, 20)] {
            for wrong in [len - 1, len + 1] {
                let mut wire = vec![0; wrong];
                wire[0] = opcode;
                assert_eq!(ViewerMessage::decode(&wire), None, "op {opcode}, {wrong}");
            }
        }
        // A key message needs a code, and may carry bytes past it.
        assert_eq!(ViewerMessage::decode(&[5, 0, 0, 0]), None);
        assert_eq!(ViewerMessage::decode(&[5, 0, 0, 0, b'x']), None);
        assert_eq!(ViewerMessage::decode(&[5, 0, 0, 2, b'x']), None);
        assert!(ViewerMessage::decode(&[5, 0, 0, 1, b'x', b'y']).is_some());
    }

    #[test]
    fn refuses_what_does_not_fit() {
        let key = |code: String| ViewerMessage::Key {
            down: true,
            modifiers: ModifierBits::default(),
            repeat: false,
            code,
        };
        assert_eq!(key(String::new()).encode(), None);
        assert_eq!(key("x".repeat(256)).encode(), None);
        assert!(key("x".repeat(255)).encode().is_some());
        let text = |len| ViewerMessage::Text {
            text: "x".repeat(len),
        };
        assert_eq!(text(0).encode(), None);
        assert_eq!(text(MAX_TEXT + 1).encode(), None);
        assert!(text(MAX_TEXT).encode().is_some());
    }

    #[test]
    fn stylus_fields() {
        let pen = Stylus {
            phase: StylusPhase::Up,
            barrel: true,
            eraser: false,
            has_hover_tilt: true,
            has_roll: false,
            position: at(1, 2),
            pressure: 3,
            tilt_x: -4,
            tilt_y: 5,
            azimuth: 6,
            roll: 7,
            seq: 0x0a0b0c0d,
        };
        let wire = bytes(
            "091701000200_0300fcff0500060007000d0c0b0a"
                .replace('_', "")
                .as_str(),
        );
        assert_eq!(
            ViewerMessage::decode(&wire),
            Some(ViewerMessage::Stylus(pen))
        );
        assert_eq!(
            ViewerMessage::Stylus(pen).encode(),
            Some(Payload::binary(wire))
        );
    }

    /// Every host message survives the wire. The bytes are those
    /// `web/input-sender.js` decodes (checked by running it under Node).
    #[test]
    fn host_messages() {
        let cases = [
            ("1001", HostMessage::CursorEmbedded { embedded: true }),
            (
                "110474657874",
                HostMessage::CursorShape {
                    cursor: "text".into(),
                },
            ),
            (
                "12000300000068c3a9",
                HostMessage::ClipboardText { text: "hé".into() },
            ),
            ("120100000000", HostMessage::ClipboardTextFetch),
            (
                "130100050000000100000002007430030061c3a9",
                HostMessage::ClipboardFiles {
                    files: vec![ClipboardFile {
                        size: (1 << 32) + 5,
                        token: "t0".into(),
                        name: "aé".into(),
                    }],
                },
            ),
            ("1401", HostMessage::SasResult { ok: true }),
            ("15", HostMessage::ClipboardRich),
            (
                "1603320500322e362e3000000400666f7273",
                HostMessage::HostUpdate(HostUpdate {
                    state: UpdateState::Downloading,
                    progress: Some(50),
                    available: "2.6.0".into(),
                    error: String::new(),
                    notes: "fors".into(),
                }),
            ),
            (
                "1606ff00000200206e0000",
                HostMessage::HostUpdate(HostUpdate {
                    state: UpdateState::Error,
                    progress: None,
                    available: String::new(),
                    error: " n".into(),
                    notes: String::new(),
                }),
            ),
            (
                "170734120080",
                HostMessage::TextFocus(TextFocus {
                    editable: true,
                    password: true,
                    position: Some(at(0x1234, 0x8000)),
                }),
            ),
            (
                "170100000000",
                HostMessage::TextFocus(TextFocus {
                    editable: true,
                    password: false,
                    position: None,
                }),
            ),
        ];
        for (hex, message) in cases {
            let wire = bytes(hex);
            assert_eq!(
                message.encode(),
                Some(Payload::binary(wire.clone())),
                "{hex}"
            );
            assert_eq!(HostMessage::decode(&wire), Some(message), "{hex}");
            // 0x15 is the whole message; anything else cut short is rejected,
            // except the fetch flag, which needs no text.
            for len in 0..wire.len() {
                assert_eq!(
                    HostMessage::decode(&wire[..len]),
                    None,
                    "{hex} cut to {len}"
                );
            }
        }
        for (text, message) in [
            (
                "display-configuration-changed",
                HostMessage::DisplayConfigurationChanged,
            ),
            ("session-locked", HostMessage::SessionLocked),
            ("session-replaced", HostMessage::SessionReplaced),
            ("direction-switched", HostMessage::DirectionSwitched),
        ] {
            assert_eq!(message.encode(), Some(Payload::text(text)));
            assert_eq!(HostMessage::decode(text.as_bytes()), Some(message));
        }
    }

    #[test]
    fn clipboard_limits() {
        assert_eq!(
            HostMessage::for_clipboard_text(""),
            HostMessage::ClipboardRich
        );
        let long = "x".repeat(MAX_CLIPBOARD_TEXT);
        let wire = HostMessage::for_clipboard_text(&long).encode().unwrap();
        assert_eq!(wire.data.len(), 6 + MAX_CLIPBOARD_TEXT);

        let longer = "x".repeat(MAX_CLIPBOARD_TEXT + 1);
        assert_eq!(
            HostMessage::for_clipboard_text(&longer),
            HostMessage::ClipboardTextFetch
        );
        assert_eq!(
            HostMessage::ClipboardText { text: longer }.encode(),
            HostMessage::ClipboardTextFetch.encode()
        );

        let file = ClipboardFile {
            size: 1,
            token: "t".into(),
            name: "n".into(),
        };
        let many = HostMessage::ClipboardFiles {
            files: vec![file; 40],
        };
        let Some(HostMessage::ClipboardFiles { files }) =
            HostMessage::decode(&many.encode().unwrap().data)
        else {
            panic!("not a file list");
        };
        assert_eq!(files.len(), MAX_CLIPBOARD_FILES);
        assert_eq!(
            HostMessage::ClipboardFiles { files: Vec::new() }.encode(),
            None
        );
    }

    #[test]
    fn positions() {
        assert_eq!(Position::from_normalized(0.0, 1.0), at(0, 65535));
        assert_eq!(Position::from_normalized(f64::NAN, 7.0), at(0, 65535));
        assert_eq!(at(65535, 0).normalized(), (1.0, 0.0));
    }

    #[test]
    fn serializes_with_serde() {
        let message = ViewerMessage::Stylus(Stylus {
            phase: StylusPhase::Down,
            barrel: false,
            eraser: false,
            has_hover_tilt: false,
            has_roll: false,
            position: at(1, 2),
            pressure: 3,
            tilt_x: 0,
            tilt_y: 0,
            azimuth: 0,
            roll: 0,
            seq: 4,
        });
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(
            serde_json::from_str::<ViewerMessage>(&json).unwrap(),
            message
        );
        let message = HostMessage::HostUpdate(HostUpdate::default());
        let json = serde_json::to_string(&message).unwrap();
        assert_eq!(serde_json::from_str::<HostMessage>(&json).unwrap(), message);
    }
}
