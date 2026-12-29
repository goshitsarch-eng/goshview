//! [`InputSink`] through the portal: EIS where the session has it, else the
//! RemoteDesktop `Notify` methods.

use std::sync::Arc;

use goshview_media::{GesturePhase, InputSink, Modifiers};
use goshview_proto::keys::evdev_from_code;

use crate::Portal;
use crate::eis::{Aim, Eis};
use crate::keys::{Keys, Layout, Stroke, keysym};
use crate::session::Session;

const SCROLL_SCALE: f64 = 0.30;
const MAX_SCROLL: f64 = 10000.0;
/// The most characters typed for one message.
const MAX_TEXT: usize = 4096;

/// BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BTN_SIDE and BTN_EXTRA, in the order of
/// the DOM's button numbers.
fn button_code(button: u32) -> Option<u32> {
    [0x110, 0x112, 0x111, 0x113, 0x114]
        .get(button as usize)
        .copied()
}

fn finite_or_zero(n: f64) -> f64 {
    if n.is_finite() { n } else { 0.0 }
}

/// A viewer's pointer and keyboard on the shared screen.
///
/// Input goes to whatever sharing session is open when it arrives, and is
/// dropped while there is none.
#[derive(Debug)]
pub struct PortalInput {
    portal: Portal,
    display_id: String,
    session: Option<Arc<Session>>,
    keys: Keys,
    /// The buttons held down.
    buttons: Vec<u32>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("streams", &self.streams)
            .finish_non_exhaustive()
    }
}

impl PortalInput {
    pub(crate) fn new(portal: Portal, display_id: &str) -> Self {
        Self {
            portal,
            display_id: display_id.to_owned(),
            session: None,
            keys: Keys::default(),
            buttons: Vec::new(),
        }
    }

    /// Positions now refer to the display `display_id`.
    pub fn set_display(&mut self, display_id: &str) {
        display_id.clone_into(&mut self.display_id);
    }

    /// Notices a session that has ended. Call now and then while no input
    /// arrives.
    pub fn idle(&mut self) {
        if self.session.as_ref().is_some_and(|s| !s.is_open()) {
            // Nothing is held on a session that is gone.
            self.session = None;
            self.keys = Keys::default();
            self.buttons.clear();
        }
    }

    fn session(&mut self) -> Option<Arc<Session>> {
        self.idle();
        if self.session.is_none() {
            self.session = self.portal.current().filter(|s| s.remote);
        }
        self.session.clone()
    }

    fn stream(&self, session: &Session) -> Option<usize> {
        self.portal
            .resolve(session, &self.display_id)
            .or_else(|| (session.streams.len() == 1).then_some(0))
    }

    fn aim<'a>(&self, session: &'a Session) -> Aim<'a> {
        let stream = self.stream(session).and_then(|i| session.streams.get(i));
        Aim {
            mapping_id: stream.map_or("", |s| &s.mapping_id),
            position: stream.and_then(|s| s.position),
            kde: session.kde,
            only_stream: session.streams.len() == 1,
        }
    }

    fn motion(&self, session: &Session, x: f64, y: f64) {
        let [x, y] = [x, y].map(|v| finite_or_zero(v).clamp(0.0, 1.0));
        let Some(index) = self.stream(session) else {
            return;
        };
        if let Some(eis) = &session.eis {
            eis.motion(self.aim(session), x, y);
            return;
        }
        let place = session.place(index);
        // Mutter reads these in the stream's pixels, not logical ones.
        let scale = if session.mutter { place.scale } else { 1.0 };
        let along =
            |fraction: f64, length: f64| (fraction * length).min((length - 1.0).max(0.0)) * scale;
        session.notify(
            "NotifyPointerMotionAbsolute",
            (
                session.streams[index].node,
                along(x, place.width),
                along(y, place.height),
            ),
        );
    }

    fn button(&self, session: &Session, code: u32, down: bool) {
        match &session.eis {
            Some(eis) => {
                eis.button(self.aim(session), code, down);
            }
            None => session.notify("NotifyPointerButton", (code as i32, u32::from(down))),
        }
    }

    fn axis(&self, session: &Session, dx: f64, dy: f64) {
        match &session.eis {
            Some(eis) => {
                eis.scroll(self.aim(session), dx, dy);
            }
            None => session.notify("NotifyPointerAxis", (dx, dy)),
        }
    }

    fn strokes(session: &Session, strokes: impl IntoIterator<Item = Stroke>) {
        for (key, down) in strokes {
            match &session.eis {
                Some(eis) => {
                    eis.key(key, down);
                }
                None => {
                    session.notify("NotifyKeyboardKeycode", (key as i32, u32::from(down)));
                }
            }
        }
    }

    /// Types with `ei_text` if the compositor offers it, and else with the
    /// keys of its current layout. A character that layout lacks is skipped:
    /// EIS takes only key codes.
    fn type_through_eis(&self, session: &Session, eis: &Eis, text: &[char]) {
        let keyboard = eis.keyboard();
        let layout = keyboard
            .as_ref()
            .and_then(|k| Layout::new(k.keymap.as_deref()?));
        let (group, locked) = keyboard.map_or((0, 0), |k| (k.group, k.locked));
        for run in text.chunk_by(|a, b| !a.is_control() && !b.is_control()) {
            if run.iter().all(|c| !c.is_control()) && eis.text(&String::from_iter(run)) {
                continue;
            }
            let Some(layout) = &layout else {
                continue;
            };
            for typing in run.iter().filter_map(|&c| layout.typing(c, group, locked)) {
                // A key the viewer holds has to come up to go down again.
                let held = self.keys.is_held(typing.key);
                let before = held.then_some((typing.key, false));
                let press = [(typing.key, true), (typing.key, false)];
                Self::strokes(
                    session,
                    before
                        .into_iter()
                        .chain(typing.modifiers.iter().map(|&m| (m, true)))
                        .chain(press)
                        .chain(typing.modifiers.iter().rev().map(|&m| (m, false)))
                        .chain(held.then_some((typing.key, true))),
                );
            }
        }
    }
}

impl InputSink for PortalInput {
    fn pointer_move(&mut self, x: f64, y: f64) {
        if let Some(session) = self.session() {
            self.motion(&session, x, y);
        }
    }

    fn pointer_button(&mut self, button: u32, down: bool) {
        let Some(code) = button_code(button) else {
            return;
        };
        let Some(session) = self.session() else {
            return;
        };
        let held = self.buttons.contains(&code);
        if down == held {
            return;
        }
        if down {
            self.buttons.push(code);
        } else {
            self.buttons.retain(|&b| b != code);
        }
        self.button(&session, code, down);
    }

    fn scroll(&mut self, dx: f64, dy: f64) {
        let [dx, dy] = [dx, dy].map(|d| finite_or_zero(d).clamp(-MAX_SCROLL, MAX_SCROLL));
        if (dx != 0.0 || dy != 0.0)
            && let Some(session) = self.session()
        {
            self.axis(&session, dx * SCROLL_SCALE, dy * SCROLL_SCALE);
        }
    }

    fn key(&mut self, code: &str, down: bool, modifiers: Modifiers) {
        let Some(key) = evdev_from_code(code) else {
            return;
        };
        if let Some(session) = self.session() {
            let strokes = self.keys.key(key, down, modifiers);
            Self::strokes(&session, strokes);
        }
    }

    fn text(&mut self, text: &str) {
        let Some(session) = self.session() else {
            return;
        };
        // A CR LF pair is one Enter.
        let text: Vec<char> = text.replace("\r\n", "\n").chars().take(MAX_TEXT).collect();
        if text.is_empty() {
            return;
        }
        // Held modifiers must not change what is typed.
        let lifted = self.keys.modifiers_down();
        Self::strokes(&session, lifted.iter().map(|&key| (key, false)));
        match &session.eis {
            Some(eis) => self.type_through_eis(&session, eis, &text),
            None => {
                for symbol in text.iter().filter_map(|&c| keysym(c)) {
                    for state in [1u32, 0] {
                        session.notify("NotifyKeyboardKeysym", (symbol as i32, state));
                    }
                }
            }
        }
        Self::strokes(&session, lifted.iter().map(|&key| (key, true)));
    }

    fn magnify(&mut self, phase: GesturePhase, position: Option<(f64, f64)>, amount: f64) {
        let Some(session) = self.session() else {
            return;
        };
        if phase == GesturePhase::End {
            Self::strokes(&session, self.keys.pinch(false));
            return;
        }
        if let Some((x, y)) = position {
            self.motion(&session, x, y);
        }
        // Control and the wheel is what a pinch means to desktop programs.
        Self::strokes(&session, self.keys.pinch(true));
        let amount = finite_or_zero(amount).clamp(-4.0, 4.0);
        if amount != 0.0 {
            self.axis(&session, 0.0, -amount * 100.0);
        }
    }

    fn release_all(&mut self) {
        self.idle();
        // Without a session there is nothing this has pressed.
        let Some(session) = self.session.clone() else {
            return;
        };
        for code in std::mem::take(&mut self.buttons) {
            self.button(&session, code, false);
        }
        Self::strokes(&session, self.keys.release_all());
    }
}

impl Drop for PortalInput {
    fn drop(&mut self) {
        self.release_all();
    }
}
