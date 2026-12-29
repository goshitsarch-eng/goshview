//! The session screen: the host's picture, a toolbar, and input going back.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use goshview_client::{Call, Host};
use goshview_proto::api;
use goshview_proto::input::{HostMessage, ModifierBits, ViewerMessage};
use goshview_rtc::session::ViewerEvent;
use gpui::{
    AnyElement, ClipboardItem, Context, CursorStyle, ImageSource, KeyDownEvent, KeyUpEvent,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, RenderImage,
    ScrollDelta, ScrollEvent, Task, Window, div, img, prelude::*, px, rgb,
};

use crate::app::{Connected, Event, Events, Root, hang_up, turn_sound_on};
use crate::input::{Fit, Held, button_number, cursor_style};
use crate::keyboard::{KeyEvent, code_for_key_name};
use crate::sound::Sound;
use crate::ui::button;
use crate::video::{Picture, Video, VideoEvent};

const TOOLBAR: f32 = 40.0;
/// Wheel notches arrive as lines; the protocol counts pixels, a hundred to a
/// notch of three lines.
const PIXELS_PER_LINE: f32 = 100.0 / 3.0;
/// How long a message stays in the toolbar.
const NOTICE_TIME: Duration = Duration::from_secs(5);
/// How often raw keys are collected when nothing else prompts it.
const KEY_POLL: Duration = Duration::from_millis(5);

/// Whether the session carries sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Audio {
    Absent,
    /// The host has been asked to add it.
    Asked,
    Present,
}

pub struct Session {
    host: Arc<Host>,
    /// `None` only while closing.
    call: Option<Call>,
    video: Video,
    sound: Sound,
    audio: Audio,
    name: String,
    displays: Vec<api::Display>,
    display_id: String,
    picture: Option<Arc<RenderImage>>,
    size: (u32, u32),
    /// The last picture was decoded on the GPU.
    hardware: bool,
    /// Pictures replaced since the last draw, still in the graphics memory.
    old: Vec<Arc<RenderImage>>,
    cursor: CursorStyle,
    held: Held,
    buttons: u8,
    status: String,
    notice: Option<(String, Instant)>,
    _tasks: [Task<()>; 2],
}

fn render_image(picture: Picture) -> Option<Arc<RenderImage>> {
    // GPUI takes blue, green, red, alpha, whatever the type's name says.
    let buffer = image::RgbaImage::from_raw(picture.width, picture.height, picture.bgra)?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![
        image::Frame::new(buffer)
    ])))
}

impl Session {
    pub fn new(connected: Connected, window: &mut Window, cx: &mut Context<Root>) -> Self {
        let keys = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(KEY_POLL).await;
                if this.update(cx, |this, _| this.collect_keys()).is_err() {
                    break;
                }
            }
        });
        let statistics = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let updated = this.update(cx, |this, cx| {
                    if let Some(session) = this.session() {
                        session.refresh_status();
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        });
        Self {
            host: connected.host,
            call: Some(connected.call),
            video: connected.video,
            sound: connected.sound,
            audio: if connected.has_audio {
                Audio::Present
            } else {
                Audio::Absent
            },
            name: connected.name,
            displays: connected.displays,
            display_id: connected.display_id,
            picture: None,
            size: (16, 9),
            hardware: false,
            old: Vec::new(),
            cursor: CursorStyle::Arrow,
            held: Held::default(),
            buttons: 0,
            status: String::new(),
            notice: None,
            _tasks: [keys, statistics],
        }
    }

    pub fn close(mut self, window: &mut Window) {
        self.sound.turn_off();
        self.old.extend(self.picture.take());
        self.drop_old_pictures(window);
        if let Some(call) = self.call.take() {
            hang_up(call);
        }
    }

    pub fn drop_old_pictures(&mut self, window: &mut Window) {
        for old in self.old.drain(..) {
            let _ = window.drop_image(old);
        }
    }

    fn send(&self, message: ViewerMessage) {
        if let Some(call) = &self.call {
            call.send(message);
        }
    }

    fn key(&mut self, code: &'static str, down: bool) {
        if let Some(message) = self.held.key(code, down) {
            self.send(message);
        }
    }

    pub fn release_keys(&mut self) {
        for message in self.held.release() {
            self.send(message);
        }
    }

    fn say(&mut self, notice: impl Into<String>) {
        self.notice = Some((notice.into(), Instant::now()));
    }

    /// Plays the host's sound or stops, asking for it first if need be.
    /// Returns whether it is now on.
    fn toggle_sound(&mut self, events: Events) -> bool {
        if self.sound.is_on() {
            self.sound.turn_off();
            return false;
        }
        turn_sound_on(&self.sound, events.clone());
        if self.audio == Audio::Absent
            && let Some(call) = &self.call
        {
            match call.offer_audio() {
                Ok(offer) => {
                    self.audio = Audio::Asked;
                    self.in_background(events, move |host, session| {
                        let answer = host.add_audio(session, &offer);
                        Ok(Some(Event::AudioAnswer(
                            answer.map_err(|error| error.to_string()),
                        )))
                    });
                }
                Err(error) => self.say(format!("No sound: {error}")),
            }
        }
        true
    }

    fn take_audio_answer(&mut self, answer: Result<String, String>) {
        let taken = answer.and_then(|sdp| match &self.call {
            Some(call) => call.accept_audio(&sdp).map_err(|error| error.to_string()),
            None => Ok(()),
        });
        match taken {
            Ok(()) => self.audio = Audio::Present,
            Err(why) => {
                self.audio = Audio::Absent;
                self.sound.turn_off();
                self.say(format!("No sound: {why}"));
            }
        }
    }

    fn refresh_status(&mut self) {
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed() > NOTICE_TIME)
        {
            self.notice = None;
        }
        let Some(stats) = self.call.as_ref().and_then(Call::stats) else {
            return;
        };
        self.status = if self.picture.is_some() {
            let decoder = if self.hardware { "GPU" } else { "CPU" };
            format!(
                "{}×{}  {:.0} ms  decoding on the {decoder}",
                self.size.0, self.size.1, stats.rtt_ms
            )
        } else {
            "Waiting for the picture…".into()
        };
    }

    fn fit(&self, window: &Window) -> Fit {
        let viewport = window.viewport_size();
        let area = (
            f32::from(viewport.width),
            f32::from(viewport.height) - TOOLBAR,
        );
        Fit::new(area, TOOLBAR, self.size)
    }

    /// Runs `work` off the interface's thread and reports what it returns.
    fn in_background(
        &self,
        events: Events,
        work: impl FnOnce(&Host, &str) -> Result<Option<Event>, goshview_client::Error> + Send + 'static,
    ) {
        let Some(session) = self.call.as_ref().map(|c| c.session_id().to_owned()) else {
            return;
        };
        let host = Arc::clone(&self.host);
        thread::spawn(move || match work(&host, &session) {
            Ok(Some(event)) => events.send(event),
            Ok(None) => {}
            Err(error) => events.send(Event::Notice(error.to_string())),
        });
    }
}

impl Root {
    /// Sends on the raw keys that have arrived.
    fn collect_keys(&mut self) {
        let keys = self.keyboard.poll();
        let Some(session) = self.session() else {
            return;
        };
        for event in keys {
            match event {
                KeyEvent::Key { code, down } => session.key(code, down),
                KeyEvent::Lost => session.release_keys(),
            }
        }
    }

    pub fn session_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let events = self.events();
        let Some(session) = self.session() else {
            return;
        };
        let mut end = None;
        match event {
            Event::Video(VideoEvent::Picture) => {
                if let Some(picture) = session.video.take() {
                    let size = (picture.width, picture.height);
                    session.hardware = picture.hardware;
                    if let Some(image) = render_image(picture) {
                        session.old.extend(session.picture.replace(image));
                        session.size = size;
                    }
                }
            }
            Event::Video(VideoEvent::KeyframeNeeded) => {
                if let Some(call) = &session.call {
                    call.request_keyframe();
                }
            }
            Event::Video(VideoEvent::Failed(why)) => end = Some(why),
            Event::Rtc(ViewerEvent::Disconnected) => {
                end = Some("The host ended the session".into());
            }
            Event::Rtc(ViewerEvent::Message { data, .. }) => match HostMessage::decode(&data) {
                Some(HostMessage::CursorShape { cursor }) => {
                    session.cursor = cursor_style(&cursor);
                }
                Some(HostMessage::ClipboardText { text }) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                Some(HostMessage::ClipboardTextFetch) => {
                    session.in_background(events, |host, _| {
                        Ok(Some(Event::Clipboard(host.clipboard()?)))
                    });
                }
                Some(HostMessage::DisplayConfigurationChanged) => {
                    session.in_background(events, |host, _| {
                        Ok(Some(Event::Displays(host.displays()?)))
                    });
                }
                Some(HostMessage::SessionReplaced) => {
                    end = Some("Another viewer took over".into());
                }
                Some(HostMessage::SessionLocked) => {
                    end = Some("The host's screen was locked".into());
                }
                Some(HostMessage::DirectionSwitched) => {
                    end = Some("The computers swapped who views whom".into());
                }
                _ => {}
            },
            Event::Rtc(_) => {}
            Event::Clipboard(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                session.say("Copied the host's clipboard");
            }
            Event::Notice(notice) => session.say(notice),
            Event::AudioAnswer(answer) => session.take_audio_answer(answer),
            Event::Switched(id) => session.display_id = id,
            Event::Displays(displays) => session.displays = displays,
            Event::Dialed(_) | Event::Machines(_) => {}
        }
        if let Some(why) = end {
            self.leave(Some(why), window, cx);
        }
    }

    fn pointer_move(&mut self, event: &MouseMoveEvent, window: &mut Window) {
        let Some(session) = self.session() else {
            return;
        };
        let fit = session.fit(window);
        let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
        // Over the margins only a drag means anything.
        if session.buttons == 0 && !fit.contains(x, y) {
            return;
        }
        session.send(ViewerMessage::PointerMove {
            modifiers: session.held.modifiers(),
            position: fit.position(x, y),
            seq: 0,
        });
    }

    fn pointer_button(
        &mut self,
        button: MouseButton,
        down: bool,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
    ) {
        let Some(session) = self.session() else {
            return;
        };
        let fit = session.fit(window);
        let (x, y) = (f32::from(at.x), f32::from(at.y));
        let number = button_number(button);
        let bit = 1 << number;
        if down {
            if !fit.contains(x, y) {
                return;
            }
            session.buttons |= bit;
        } else {
            if session.buttons & bit == 0 {
                return;
            }
            session.buttons &= !bit;
        }
        session.send(ViewerMessage::PointerButton {
            down,
            modifiers: session.held.modifiers(),
            button: number,
            position: fit.position(x, y),
            seq: 0,
        });
    }

    fn scroll(&mut self, event: &ScrollEvent, window: &mut Window) {
        let Some(session) = self.session() else {
            return;
        };
        let fit = session.fit(window);
        let (dx, dy) = match event.delta {
            ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
            ScrollDelta::Lines(delta) => (delta.x * PIXELS_PER_LINE, delta.y * PIXELS_PER_LINE),
        };
        session.send(ViewerMessage::Wheel {
            modifiers: ModifierBits(session.held.modifiers().0),
            pixels: true,
            position: Some(fit.position(f32::from(event.position.x), f32::from(event.position.y))),
            // GPUI counts up and left as positive; the protocol, down and right.
            dx: -dx,
            dy: -dy,
        });
    }

    fn key_down(&mut self, event: &KeyDownEvent) {
        if self.keyboard.is_raw() {
            self.collect_keys();
        } else if let Some(code) = code_for_key_name(&event.keystroke.key)
            && let Some(session) = self.session()
        {
            session.key(code, true);
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent) {
        if self.keyboard.is_raw() {
            self.collect_keys();
        } else if let Some(code) = code_for_key_name(&event.keystroke.key)
            && let Some(session) = self.session()
        {
            session.key(code, false);
        }
    }

    fn modifiers_changed(&mut self, event: &ModifiersChangedEvent) {
        if self.keyboard.is_raw() {
            self.collect_keys();
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        let now = event.modifiers;
        let held = session.held.modifiers();
        for (down, was, code) in [
            (now.shift, held.shift(), "ShiftLeft"),
            (now.control, held.ctrl(), "ControlLeft"),
            (now.alt, held.alt(), "AltLeft"),
            (now.platform, held.meta(), "MetaLeft"),
        ] {
            if down != was {
                session.key(code, down);
            }
        }
    }

    fn toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(session) = self.session() else {
            return div().into_any_element();
        };
        let displays = session.displays.iter().enumerate().map(|(index, display)| {
            let id = display.id.clone();
            let active = display.id == session.display_id;
            button(("display", index), display.name.clone(), active).on_click(cx.listener(
                move |this, _, _, cx| {
                    let events = this.events();
                    let id = id.clone();
                    if let Some(session) = this.session() {
                        session.in_background(events, move |host, session| {
                            let request = api::DisplaySwitchRequest {
                                display_id: id.clone(),
                                ..Default::default()
                            };
                            host.switch_display(session, &request)?;
                            Ok(Some(Event::Switched(id)))
                        });
                    }
                    cx.notify();
                },
            ))
        });
        div()
            .h(px(TOOLBAR))
            .w_full()
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .overflow_hidden()
            .child(div().flex_none().child(session.name.clone()))
            .children(displays)
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .text_color(rgb(0x9ca3af))
                    .child(match &session.notice {
                        Some((notice, _)) => notice.clone(),
                        None => session.status.clone(),
                    }),
            )
            .child(
                button(
                    "sound",
                    if session.sound.is_on() {
                        "Sound on"
                    } else {
                        "Sound off"
                    },
                    session.sound.is_on(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    let events = this.events();
                    if let Some(session) = this.session() {
                        let on = session.toggle_sound(events);
                        this.set_muted(!on);
                    }
                    cx.notify();
                })),
            )
            .child(
                button("send-clipboard", "Send clipboard", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        let text = cx.read_from_clipboard().and_then(|item| item.text());
                        let events = this.events();
                        let Some(session) = this.session() else {
                            return;
                        };
                        match text {
                            Some(text) => session.in_background(events, move |host, _| {
                                host.set_clipboard(&text)?;
                                Ok(Some(Event::Notice("Sent your clipboard".into())))
                            }),
                            None => session.say("Your clipboard has no text"),
                        }
                        cx.notify();
                    },
                )),
            )
            .child(
                button("get-clipboard", "Get clipboard", false).on_click(cx.listener(
                    |this, _, _, _| {
                        let events = this.events();
                        if let Some(session) = this.session() {
                            session.in_background(events, |host, _| {
                                Ok(Some(Event::Clipboard(host.clipboard()?)))
                            });
                        }
                    },
                )),
            )
            .child(
                button("fullscreen", "Full screen", false)
                    .on_click(|_, window, _| window.toggle_fullscreen()),
            )
            .child(
                button("disconnect", "Disconnect", false)
                    .on_click(cx.listener(|this, _, window, cx| this.leave(None, window, cx))),
            )
            .into_any_element()
    }

    pub fn session_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let toolbar = self.toolbar(cx);
        let focus = self.focus.clone();
        let picture = self.session().map(|session| {
            let fit = session.fit(window);
            div()
                .absolute()
                .left(px(0.))
                .top(px(TOOLBAR))
                .right(px(0.))
                .bottom(px(0.))
                .bg(rgb(0x000000))
                .cursor(session.cursor)
                .children(session.picture.clone().map(|image| {
                    img(ImageSource::Render(image))
                        .absolute()
                        .left(px(fit.left))
                        .top(px(fit.top - TOOLBAR))
                        .w(px(fit.width))
                        .h(px(fit.height))
                }))
        });
        let buttons = [
            MouseButton::Left,
            MouseButton::Middle,
            MouseButton::Right,
            MouseButton::Navigate(gpui::NavigationDirection::Back),
            MouseButton::Navigate(gpui::NavigationDirection::Forward),
        ];
        let screen = picture.map(|mut screen| {
            for which in buttons {
                screen = screen
                    .on_mouse_down(
                        which,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            this.pointer_button(which, true, event.position, window);
                        }),
                    )
                    .on_mouse_up(
                        which,
                        cx.listener(move |this, event: &MouseUpEvent, window, _| {
                            this.pointer_button(which, false, event.position, window);
                        }),
                    )
                    .on_mouse_up_out(
                        which,
                        cx.listener(move |this, event: &MouseUpEvent, window, _| {
                            this.pointer_button(which, false, event.position, window);
                        }),
                    );
            }
            screen
                .on_mouse_move(cx.listener(|this, event, window, _| {
                    this.pointer_move(event, window);
                }))
                .on_scroll(cx.listener(|this, event, window, _| {
                    this.scroll(event, window);
                }))
        });
        div()
            .size_full()
            .relative()
            .track_focus(&focus)
            .on_key_down(cx.listener(|this, event, _, _| this.key_down(event)))
            .on_key_up(cx.listener(|this, event, _, _| this.key_up(event)))
            .on_modifiers_changed(cx.listener(|this, event, _, _| this.modifiers_changed(event)))
            .child(toolbar)
            .children(screen)
    }
}
