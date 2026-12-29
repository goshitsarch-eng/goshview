use super::*;
use goshview_proto::input::ModifierBits;

#[derive(Debug, PartialEq)]
enum Call {
    Move(f64, f64),
    Button(u32, bool),
    Scroll(f64, f64),
    Key(String, bool, Modifiers),
    Text(String),
    Magnify(GesturePhase, Option<(f64, f64)>, f64),
    ReleaseAll,
}
use Call::{Button, Move};

#[derive(Default)]
struct Sink(Vec<Call>);

impl InputSink for Sink {
    fn pointer_move(&mut self, x: f64, y: f64) {
        self.0.push(Move(x, y));
    }
    fn pointer_button(&mut self, button: u32, down: bool) {
        self.0.push(Button(button, down));
    }
    fn scroll(&mut self, dx: f64, dy: f64) {
        self.0.push(Call::Scroll(dx, dy));
    }
    fn key(&mut self, code: &str, down: bool, modifiers: Modifiers) {
        self.0.push(Call::Key(code.into(), down, modifiers));
    }
    fn text(&mut self, text: &str) {
        self.0.push(Call::Text(text.into()));
    }
    fn magnify(&mut self, phase: GesturePhase, position: Option<(f64, f64)>, amount: f64) {
        self.0.push(Call::Magnify(phase, position, amount));
    }
    fn release_all(&mut self) {
        self.0.push(Call::ReleaseAll);
    }
}

fn run(dispatcher: &mut Dispatcher, message: &ViewerMessage) -> Vec<Call> {
    let mut sink = Sink::default();
    dispatcher.apply(message, &mut sink);
    sink.0
}

const ORIGIN: Position = Position { x: 0, y: 0 };
const CORNER: Position = Position { x: 65535, y: 65535 };

fn motion(seq: u32) -> ViewerMessage {
    ViewerMessage::PointerMove {
        modifiers: ModifierBits::default(),
        position: CORNER,
        seq,
    }
}

fn button(down: bool, seq: u32) -> ViewerMessage {
    ViewerMessage::PointerButton {
        down,
        modifiers: ModifierBits::default(),
        button: 2,
        position: ORIGIN,
        seq,
    }
}

fn pen(phase: StylusPhase, seq: u32) -> ViewerMessage {
    ViewerMessage::Stylus(Stylus {
        phase,
        barrel: false,
        eraser: false,
        has_hover_tilt: false,
        has_roll: false,
        position: CORNER,
        pressure: 100,
        tilt_x: 0,
        tilt_y: 0,
        azimuth: 0,
        roll: 0,
        seq,
    })
}

#[test]
fn drops_motion_that_arrives_late() {
    let mut d = Dispatcher::new();
    assert_eq!(run(&mut d, &motion(5)), [Move(1.0, 1.0)]);
    assert_eq!(run(&mut d, &motion(5)), []);
    assert_eq!(run(&mut d, &motion(4)), []);
    // Unnumbered motion is never late.
    assert_eq!(run(&mut d, &motion(0)), [Move(1.0, 1.0)]);
    assert_eq!(run(&mut d, &motion(1)), [Move(1.0, 1.0)]);
    // A button press is reliable: it applies, and later motion counts from it.
    assert_eq!(
        run(&mut d, &button(true, 10)),
        [Move(0.0, 0.0), Button(2, true)]
    );
    assert_eq!(run(&mut d, &motion(9)), []);
    assert_eq!(run(&mut d, &motion(11)), [Move(1.0, 1.0)]);
}

#[test]
fn sequence_numbers_wrap() {
    let mut d = Dispatcher::new();
    run(&mut d, &motion(u32::MAX));
    assert_eq!(run(&mut d, &motion(1)), [Move(1.0, 1.0)]);
    assert_eq!(run(&mut d, &motion(u32::MAX - 1)), []);
}

#[test]
fn passes_input_through() {
    let mut d = Dispatcher::new();
    let wheel = |position| ViewerMessage::Wheel {
        modifiers: ModifierBits::default(),
        pixels: true,
        position,
        dx: 1.5,
        dy: -2.0,
    };
    assert_eq!(
        run(&mut d, &wheel(Some(CORNER))),
        [Move(1.0, 1.0), Call::Scroll(1.5, -2.0)]
    );
    assert_eq!(run(&mut d, &wheel(None)), [Call::Scroll(1.5, -2.0)]);
    let key = ViewerMessage::Key {
        down: true,
        modifiers: ModifierBits(ModifierBits::SHIFT | ModifierBits::META | 16),
        repeat: false,
        code: "KeyA".into(),
    };
    let modifiers = Modifiers {
        shift: true,
        ctrl: false,
        alt: false,
        meta: true,
    };
    assert_eq!(
        run(&mut d, &key),
        [Call::Key("KeyA".into(), true, modifiers)]
    );
    let text = ViewerMessage::Text { text: "hé".into() };
    assert_eq!(run(&mut d, &text), [Call::Text("hé".into())]);
    let pinch = ViewerMessage::Magnify {
        phase: MagnifyPhase::Change,
        position: None,
        amount: f32::INFINITY,
    };
    assert_eq!(
        run(&mut d, &pinch),
        [Call::Magnify(GesturePhase::Change, None, 0.0)]
    );
}

#[test]
fn leaves_control_messages_to_the_caller() {
    let mut d = Dispatcher::new();
    let mut sink = Sink::default();
    for message in [
        ViewerMessage::RequestKeyframe,
        ViewerMessage::VideoReady,
        ViewerMessage::SecureAttention,
    ] {
        assert!(!d.apply(&message, &mut sink));
    }
    assert_eq!(sink.0, []);
}

#[test]
fn a_pen_is_the_left_button() {
    let mut d = Dispatcher::new();
    let at = Move(1.0, 1.0);
    assert_eq!(run(&mut d, &pen(StylusPhase::Hover, 1)), [at]);
    assert_eq!(
        run(&mut d, &pen(StylusPhase::Down, 2)),
        [Move(1.0, 1.0), Button(0, true)]
    );
    assert_eq!(run(&mut d, &pen(StylusPhase::Move, 3)), [Move(1.0, 1.0)]);
    // Stale hover, and the mouse, do not move the stroke.
    assert_eq!(run(&mut d, &pen(StylusPhase::Hover, 2)), []);
    assert_eq!(run(&mut d, &motion(1)), []);
    // A late lift still lifts.
    assert_eq!(
        run(&mut d, &pen(StylusPhase::Up, 1)),
        [Move(1.0, 1.0), Button(0, false)]
    );
    // A click while the pen is down lifts it first.
    run(&mut d, &pen(StylusPhase::Down, 4));
    assert_eq!(
        run(&mut d, &button(true, 2)),
        [Button(0, false), Move(0.0, 0.0), Button(2, true)]
    );
}

#[test]
fn release_all_forgets_the_pen() {
    let mut d = Dispatcher::new();
    run(&mut d, &pen(StylusPhase::Down, 9));
    let mut sink = Sink::default();
    d.release_all(&mut sink);
    assert_eq!(sink.0, [Call::ReleaseAll]);
    // Numbering starts over, and the button is not held any more.
    assert_eq!(run(&mut d, &pen(StylusPhase::Hover, 1)), [Move(1.0, 1.0)]);
}
