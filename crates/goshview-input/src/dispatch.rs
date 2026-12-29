//! Applies a viewer's input messages to an [`InputSink`].

use goshview_media::{GesturePhase, InputSink, Modifiers};
use goshview_proto::input::{MagnifyPhase, Position, Stylus, StylusPhase, ViewerMessage};

/// Keeps what has to be remembered between one viewer's messages. Use one per
/// viewer.
#[derive(Debug, Default)]
pub struct Dispatcher {
    /// The number of the last pointer message acted on.
    pointer_seq: u32,
    /// The number of the last pen sample acted on.
    pen_seq: Option<u32>,
    /// The pen touches the screen, which holds the left button.
    pen_down: bool,
}

/// Whether sequence number `a` comes after `b`, allowing for wrap-around.
fn newer(a: u32, b: u32) -> bool {
    a.wrapping_sub(b).cast_signed() > 0
}

fn move_to<S: InputSink + ?Sized>(sink: &mut S, position: Position) {
    let (x, y) = position.normalized();
    sink.pointer_move(x, y);
}

impl Dispatcher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Passes an input message on to `sink`, and returns whether it did.
    /// Messages that are not input are left to the caller, and pointer motion
    /// overtaken by a later message is dropped.
    ///
    /// A pen is played as the mouse: its tip is the left button.
    pub fn apply<S: InputSink + ?Sized>(&mut self, message: &ViewerMessage, sink: &mut S) -> bool {
        match *message {
            ViewerMessage::PointerMove { position, seq, .. } => {
                if seq != 0 && self.pointer_seq != 0 && !newer(seq, self.pointer_seq) {
                    return false;
                }
                self.pointer_seq = seq;
                // A mouse does not drag the pen's stroke elsewhere.
                if self.pen_down {
                    return false;
                }
                move_to(sink, position);
            }
            ViewerMessage::PointerButton {
                down,
                button,
                position,
                seq,
                ..
            } => {
                self.pointer_seq = seq;
                self.lift_pen(sink);
                move_to(sink, position);
                sink.pointer_button(button.into(), down);
            }
            ViewerMessage::Wheel {
                position, dx, dy, ..
            } => {
                self.lift_pen(sink);
                if let Some(position) = position {
                    move_to(sink, position);
                }
                sink.scroll(dx.into(), dy.into());
            }
            ViewerMessage::Key {
                down,
                modifiers,
                ref code,
                ..
            } => {
                let modifiers = Modifiers {
                    shift: modifiers.shift(),
                    ctrl: modifiers.ctrl(),
                    alt: modifiers.alt(),
                    meta: modifiers.meta(),
                };
                sink.key(code, down, modifiers);
            }
            ViewerMessage::Text { ref text } => sink.text(text),
            ViewerMessage::Magnify {
                phase,
                position,
                amount,
            } => {
                self.lift_pen(sink);
                let phase = match phase {
                    MagnifyPhase::Begin => GesturePhase::Begin,
                    MagnifyPhase::Change => GesturePhase::Change,
                    MagnifyPhase::End => GesturePhase::End,
                };
                let amount = if amount.is_finite() {
                    f64::from(amount)
                } else {
                    0.0
                };
                sink.magnify(phase, position.map(Position::normalized), amount);
            }
            ViewerMessage::Stylus(pen) => return self.stylus(pen, sink),
            ViewerMessage::RequestKeyframe
            | ViewerMessage::VideoReady
            | ViewerMessage::SecureAttention => return false,
        }
        true
    }

    /// Lets go of everything, for when the viewer goes away.
    pub fn release_all<S: InputSink + ?Sized>(&mut self, sink: &mut S) {
        self.pen_seq = None;
        self.pen_down = false;
        sink.release_all();
    }

    fn lift_pen<S: InputSink + ?Sized>(&mut self, sink: &mut S) {
        if std::mem::take(&mut self.pen_down) {
            sink.pointer_button(0, false);
        }
    }

    fn stylus<S: InputSink + ?Sized>(&mut self, pen: Stylus, sink: &mut S) -> bool {
        let is_new = pen.seq != 0 && self.pen_seq.is_none_or(|last| newer(pen.seq, last));
        // Late motion is dropped; a late touch or lift still counts.
        if matches!(pen.phase, StylusPhase::Hover | StylusPhase::Move) && pen.seq != 0 && !is_new {
            return false;
        }
        if is_new {
            self.pen_seq = Some(pen.seq);
        }
        move_to(sink, pen.position);
        let down = match pen.phase {
            StylusPhase::Down => true,
            StylusPhase::Move => self.pen_down,
            StylusPhase::Hover | StylusPhase::Up => false,
        };
        if down != self.pen_down {
            self.pen_down = down;
            sink.pointer_button(0, down);
        }
        true
    }
}

#[cfg(test)]
mod tests;
