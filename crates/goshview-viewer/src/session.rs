//! The session screen: the host's picture under a header of controls, and
//! input going back.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use goshui::CarbonIcon;
use goshui::controls::{Button, ButtonKind, ContentSwitcher, ControlSize, FileDialog, IconButton};
use goshui::kit::component::WindowExt as _;
use goshui::kit::{
    AnyElement, App, Bounds, ClipboardItem, Context, Corners, CursorStyle, Decorations,
    ExternalPaths, InteractiveElement as _, IntoElement, KeyUpEvent, Keystroke,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    NavigationDirection, ParentElement as _, Pixels, Point, RenderImage, ScrollDelta, ScrollEvent,
    Styled as _, Subscription, Task, WeakEntity, Window, black, canvas, div, point, px, size,
};
use goshui::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use goshui::own_controls::readable;
use goshui::shell::Header;
use goshui::theme::{scaled, scaled_px};
use goshview_client::{Call, CallOptions, Host};
use goshview_proto::api;
use goshview_proto::desktop::{UserFolder, user_folder};
use goshview_proto::input::{ClipboardFile, HostMessage, ModifierBits, ViewerMessage};
use goshview_rtc::VideoCodec;
use goshview_rtc::session::ViewerEvent;

use crate::app::{Goshview, chord};
use crate::connect::{Connected, Event, Events, hang_up, turn_sound_on};
use crate::files::Transfer;
use crate::input::{Fit, Held, button_number, cursor_style};
use crate::keyboard::{KeyEvent, Stroke, code_for_key_name};
use crate::pace::Pace;
use crate::sound::Sound;
use crate::video::{Picture, Video, VideoEvent};

/// Wheel notches arrive as lines; the protocol counts pixels, a hundred to a
/// notch of three lines.
const PIXELS_PER_LINE: f32 = 100.0 / 3.0;
/// How long a message stays in the header.
const NOTICE_TIME: Duration = Duration::from_secs(5);
/// How often raw keys are collected when nothing else prompts it.
const KEY_POLL: Duration = Duration::from_millis(5);
/// Pictures a second asked of the host in a hidden tab: the fewest there are
/// to ask for. Hosts ignore anything but 30, 60, 90 and 120.
const HIDDEN_FPS: u32 = 30;
/// From this width, at 100%, the header's controls are words.
const WORDS: f32 = 1100.;
/// From this width there is room for the line about the picture.
const STATUS: f32 = 640.;
/// Below this width the less used controls are behind one button.
const FOLDED: f32 = 440.;
/// What the buttons to minimise, maximise and close take, where the window
/// draws them itself.
const WINDOW_BUTTONS: f32 = 102.;

/// What a control of the header does.
type Run = fn(&mut Goshview, &mut Window, &mut Context<Goshview>);

/// The controls of the header that go behind one button in a narrow window.
const LESS_USED: [(&str, &str, CarbonIcon, Run); 4] = [
    (
        "send-files",
        "Send files",
        CarbonIcon::Attachment,
        |this, window, cx| this.choose_files(window, cx),
    ),
    (
        "send-clipboard",
        "Send clipboard",
        CarbonIcon::Upload,
        |this, _, cx| this.send_clipboard(cx),
    ),
    (
        "get-clipboard",
        "Get clipboard",
        CarbonIcon::Download,
        |this, _, _| this.get_clipboard(),
    ),
    (
        "fullscreen",
        "Full screen",
        CarbonIcon::Maximize,
        |_, window, _| window.toggle_fullscreen(),
    ),
];

/// A control's words and sign as things stand: full screen is left the way it
/// is entered, and files on their way are stopped where they were started.
fn now(
    (fullscreen, transferring): (bool, bool),
    id: &str,
    label: &'static str,
    icon: CarbonIcon,
) -> (&'static str, CarbonIcon) {
    match id {
        "fullscreen" if fullscreen => ("Leave full screen", CarbonIcon::Minimize),
        "send-files" if transferring => ("Stop files", CarbonIcon::Close),
        _ => (label, icon),
    }
}

/// What there is room for in the header.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Room {
    words: bool,
    status: bool,
    folded: bool,
}

impl Room {
    /// `width` is the window's at 100%. `window_buttons` says that the header
    /// also holds the window's own buttons, as it does on GNOME.
    fn of(width: f32, window_buttons: bool) -> Self {
        let width = if window_buttons {
            width - WINDOW_BUTTONS
        } else {
            width
        };
        Self {
            words: width >= WORDS,
            status: width >= STATUS,
            folded: width < FOLDED,
        }
    }
}

/// Shows the display at a place in the list.
type Choose = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// The displays of a host that has more than one.
#[derive(Clone)]
struct Displays {
    names: Vec<String>,
    shown: usize,
    choose: Choose,
}

impl Displays {
    /// Side by side, for a header with room for them.
    fn switcher(&self) -> AnyElement {
        // The switcher fills what it is given, so it is given room for the
        // longest name beside each other.
        let longest = self.names.iter().map(|n| n.chars().count()).max();
        let each = (longest.unwrap_or(0) as f32 * 8. + 40.).clamp(80., 200.);
        let choose = Rc::clone(&self.choose);
        let mut switcher = ContentSwitcher::new("displays", "Display of the host")
            .size(ControlSize::Small)
            .low_contrast()
            .selected(self.shown);
        for name in &self.names {
            switcher = switcher.option(name.clone());
        }
        div()
            .flex_none()
            .w(scaled(each * self.names.len() as f32))
            .child(switcher.on_select(move |index, window, cx| choose(index, window, cx)))
            .into_any_element()
    }

    /// Items of a menu, one for each.
    fn items(&self, mut menu: PopupMenu) -> PopupMenu {
        for (index, name) in self.names.iter().enumerate() {
            let choose = Rc::clone(&self.choose);
            menu = menu.item(
                PopupMenuItem::new(name.clone())
                    .checked(index == self.shown)
                    .on_click(move |_, window, cx| choose(index, window, cx)),
            );
        }
        menu
    }
}

const BUTTONS: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Middle,
    MouseButton::Right,
    MouseButton::Navigate(NavigationDirection::Back),
    MouseButton::Navigate(NavigationDirection::Forward),
];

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
    /// `None` only while closing, and in tests.
    call: Option<Call>,
    video: Video,
    sound: Sound,
    audio: Audio,
    pub name: String,
    displays: Vec<api::Display>,
    display_id: String,
    picture: Option<Arc<RenderImage>>,
    size: (u32, u32),
    /// The last picture was decoded on the GPU.
    hardware: bool,
    codec: VideoCodec,
    /// Pictures replaced since the last draw, still in the graphics memory.
    old: Vec<Arc<RenderImage>>,
    /// Where in the window the picture may be drawn, as last laid out.
    area: Bounds<Pixels>,
    cursor: CursorStyle,
    pub held: Held,
    buttons: u8,
    status: String,
    /// The video received when the status line was last written, and when.
    counted: (u64, Instant),
    /// The pictures a second asked of the host while it is on screen.
    pace: Pace,
    /// When the host was last asked what it sends, and whether it has yet to
    /// answer.
    asked: (Instant, bool),
    /// What the host last said it encodes with.
    encoder: String,
    /// The files the host last said are on its clipboard, to be had from it.
    pub(crate) offered: Vec<ClipboardFile>,
    /// Files on their way, to the host or from it.
    pub(crate) transfer: Option<Transfer>,
    pub(crate) notice: Option<(String, Instant)>,
    /// The attempt that opened it, which its events are marked with.
    pub id: u64,
    /// The address it was opened at.
    pub origin: String,
    /// Whether to play this host's sound while it is on screen.
    sound_wanted: bool,
    /// In a tab that is not the one on screen.
    hidden: bool,
    /// Typing a saved password. The keyboard waits until it is done.
    pub(crate) typing: Option<Task<()>>,
    /// Everything sent to the host, for tests to read.
    #[cfg(test)]
    pub(crate) sent: std::cell::RefCell<Vec<ViewerMessage>>,
}

fn render_image(picture: Picture) -> Option<Arc<RenderImage>> {
    // GPUI takes blue, green, red, alpha, whatever the type's name says.
    let buffer = image::RgbaImage::from_raw(picture.width, picture.height, picture.bgra)?;
    Some(Arc::new(RenderImage::new(smallvec::smallvec![
        image::Frame::new(buffer)
    ])))
}

fn fit(area: Bounds<Pixels>, picture: (u32, u32)) -> Fit {
    Fit::new(
        (f32::from(area.origin.x), f32::from(area.origin.y)),
        (f32::from(area.size.width), f32::from(area.size.height)),
        picture,
    )
}

/// Takes every keystroke of a session before the window can act on it: Tab,
/// Enter and Ctrl+Q are the host's while it is on screen.
pub fn session_keys(window: &mut Window, cx: &mut Context<Goshview>) -> Subscription {
    let view = cx.weak_entity();
    let ours = window.window_handle();
    cx.intercept_keystrokes(move |event, window, cx| {
        if window.window_handle() != ours {
            return;
        }
        let taken = view
            .update(cx, |this, cx| {
                this.session_keystroke(&event.keystroke, window, cx)
            })
            .unwrap_or(false);
        if taken {
            cx.stop_propagation();
        }
    })
}

/// How often a host is asked what it sends, to set the rate asked of it.
const PACE_EVERY: Duration = Duration::from_secs(2);

/// What runs while any session is open: collecting raw keys, and keeping the
/// line about the picture current.
pub fn session_tasks(window: &mut Window, cx: &mut Context<Goshview>) -> [Task<()>; 2] {
    let keys = cx.spawn_in(window, async move |this, cx| {
        loop {
            cx.background_executor().timer(KEY_POLL).await;
            let collected = this.update_in(cx, |this, window, cx| this.collect_keys(window, cx));
            if collected.is_err() {
                break;
            }
        }
    });
    let statistics = cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let updated = this.update(cx, |this, cx| {
                let events = this.shown().map(|id| this.events_for(id));
                if let (Some(session), Some(events)) = (this.session(), events) {
                    session.refresh_status();
                    session.ask_what_is_sent(events);
                    cx.notify();
                }
            });
            if updated.is_err() {
                break;
            }
        }
    });
    [keys, statistics]
}

impl Session {
    pub fn new(connected: Connected, id: u64, origin: String) -> Self {
        let sound_wanted = connected.sound.is_on();
        Self {
            host: connected.host,
            call: connected.call,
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
            codec: VideoCodec::H264,
            old: Vec::new(),
            area: Bounds::default(),
            cursor: CursorStyle::Arrow,
            held: Held::default(),
            buttons: 0,
            status: "Waiting for the picture…".into(),
            counted: (0, Instant::now()),
            pace: Pace::new(CallOptions::default().fps),
            asked: (Instant::now(), false),
            encoder: String::new(),
            offered: Vec::new(),
            transfer: None,
            notice: None,
            id,
            origin,
            sound_wanted,
            hidden: false,
            typing: None,
            #[cfg(test)]
            sent: Default::default(),
        }
    }

    /// Takes the newest picture, if one waits. The decoder announces no other
    /// until this one is taken.
    pub fn take_picture(&mut self) {
        let Some(picture) = self.video.take() else {
            return;
        };
        let size = (picture.width, picture.height);
        let how = (picture.codec, picture.hardware);
        if self.picture.is_none() || how != (self.codec, self.hardware) {
            // For whoever started it from a terminal to see what is in use.
            eprintln!(
                "goshview: {}: {} video, decoded on the {}",
                self.name,
                codec_name(how.0),
                decoder_name(how.1)
            );
        }
        (self.codec, self.hardware) = how;
        if let Some(image) = render_image(picture) {
            self.old.extend(self.picture.replace(image));
            self.size = size;
        }
    }

    /// A session out of sight plays and decodes nothing, and asks its host for
    /// fewer pictures.
    pub fn set_hidden(&mut self, hidden: bool, events: Events) {
        if std::mem::replace(&mut self.hidden, hidden) == hidden {
            return;
        }
        self.video.set_paused(hidden);
        if hidden {
            // A password is not typed where nobody is looking.
            self.stop_typing();
            self.sound.turn_off();
        } else {
            if let Some(call) = &self.call {
                call.request_keyframe();
            }
            if self.sound_wanted {
                turn_sound_on(&self.sound, events.clone());
            }
        }
        // Back on screen, what its network was last found to carry.
        let fps = if hidden {
            HIDDEN_FPS.min(self.pace.rate())
        } else {
            self.pace.rate()
        };
        self.ask_for_rate(fps, events);
    }

    fn ask_for_rate(&self, fps: u32, events: Events) {
        self.in_background(events, move |host, session| {
            let request = api::StreamRequest {
                fps: Some(fps),
                ..Default::default()
            };
            // A host that cannot slow down carries on as before.
            let _ = host.change_stream(session, &request);
            Ok(None)
        });
    }

    /// Asks the host, every so often, what it is sending. The answer comes as
    /// [`Event::Sending`].
    fn ask_what_is_sent(&mut self, events: Events) {
        let (when, waiting) = self.asked;
        if self.hidden || waiting || when.elapsed() < PACE_EVERY || self.picture.is_none() {
            return;
        }
        let Some(session) = self.call.as_ref().map(|c| c.session_id().to_owned()) else {
            return;
        };
        self.asked = (Instant::now(), true);
        let host = Arc::clone(&self.host);
        thread::spawn(move || events.send(Event::Sending(host.session_stats(&session).ok())));
    }

    /// Asks for fewer pictures when the host has too few bits for them all to
    /// be sharp, and for more again when it has plenty.
    fn take_what_is_sent(&mut self, sent: Option<api::SessionStats>, events: Events) {
        self.asked.1 = false;
        let Some(sent) = sent.filter(|_| !self.hidden) else {
            return;
        };
        // Once, and again if the host turns to another: it says much about
        // why a picture is slow or soft.
        if sent.encoder_implementation != self.encoder {
            self.encoder = sent.encoder_implementation;
            eprintln!(
                "goshview: {}: the host encodes with {}",
                self.name, self.encoder
            );
        }
        let (width, height) = (sent.frame_width, sent.frame_height);
        if let Some(fps) = self
            .pace
            .check(sent.target_bitrate, width, height, self.codec)
        {
            self.ask_for_rate(fps, events);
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
        #[cfg(test)]
        self.sent.borrow_mut().push(message.clone());
        if let Some(call) = &self.call {
            call.send(message);
        }
    }

    /// A key of this computer's keyboard.
    fn key(&mut self, code: &'static str, down: bool) {
        // While a password is typed, another key would land in the middle of it.
        if self.typing.is_none()
            && let Some(message) = self.held.key(code, down)
        {
            self.send(message);
        }
    }

    pub(crate) fn is_typing(&self) -> bool {
        self.typing.is_some()
    }

    pub(crate) fn type_stroke(&mut self, stroke: Stroke) {
        match stroke {
            Stroke::Key { code, down } => {
                if let Some(message) = self.held.key(code, down) {
                    self.send(message);
                }
            }
            Stroke::Text(character) => self.send(ViewerMessage::Text {
                text: character.to_string(),
            }),
        }
    }

    pub(crate) fn typed(&mut self) {
        self.typing = None;
        self.say("Password typed. Press Enter there.");
    }

    fn stop_typing(&mut self) {
        if self.typing.take().is_some() {
            self.release_keys();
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

    /// Sends files and folders to the host's Downloads folder, unless others
    /// are on their way.
    pub fn send_files(&mut self, paths: Vec<PathBuf>, events: Events) {
        if paths.is_empty() {
            return;
        }
        if self.transfer.is_some() {
            self.say("Files are already on their way: wait, or stop them first");
            return;
        }
        self.notice = None;
        self.transfer = Some(Transfer::send(Arc::clone(&self.host), paths, events));
    }

    /// Saves the files the host has on its clipboard into the Downloads
    /// folder here.
    fn save_files(&mut self, offered: Vec<ClipboardFile>, events: Events) {
        if self.transfer.is_some() {
            self.say("Files are already on their way: wait, or stop them first");
            return;
        }
        self.notice = None;
        let folder = user_folder(UserFolder::Downloads);
        let host = Arc::clone(&self.host);
        self.transfer = Some(Transfer::fetch(host, offered, folder, events));
    }

    /// Stops the files on their way. Whether there were any.
    fn stop_files(&mut self) -> bool {
        self.transfer.as_ref().map(Transfer::stop).is_some()
    }

    /// The line about the picture, or about what matters more just now.
    fn line(&self) -> String {
        match (&self.notice, &self.transfer) {
            (Some((notice, _)), _) => notice.clone(),
            (None, Some(transfer)) => transfer.line(),
            (None, None) => self.status.clone(),
        }
    }

    /// Plays the host's sound or stops, asking for it first if need be.
    /// Returns whether it is now on.
    fn toggle_sound(&mut self, events: Events) -> bool {
        if self.sound.is_on() {
            self.sound.turn_off();
            self.sound_wanted = false;
            return false;
        }
        self.sound_wanted = true;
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
        let (before, since) = self.counted;
        self.counted = (self.video.received(), Instant::now());
        let bits = self.counted.0.saturating_sub(before) as f64 * 8.0;
        let rate = bits / since.elapsed().as_secs_f64().max(0.001) / 1e6;
        self.status = if self.picture.is_some() {
            let (codec, decoder) = (codec_name(self.codec), decoder_name(self.hardware));
            // Only when it is not all the pictures there could be.
            let pace = if self.pace.is_full() {
                String::new()
            } else {
                format!("  {} a second to stay sharp", self.pace.rate())
            };
            format!(
                "{}×{}  {:.0} ms  {rate:.1} Mbit/s  {codec} decoded on the {decoder}{pace}",
                self.size.0, self.size.1, stats.rtt_ms
            )
        } else {
            "Waiting for the picture…".into()
        };
    }

    fn switch_to(&self, events: Events, id: String) {
        self.in_background(events, move |host, session| {
            let request = api::DisplaySwitchRequest {
                display_id: id.clone(),
                ..Default::default()
            };
            host.switch_display(session, &request)?;
            Ok(Some(Event::Switched(id)))
        });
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

fn codec_name(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "H.264",
        VideoCodec::H265 => "H.265",
    }
}

fn decoder_name(hardware: bool) -> &'static str {
    if hardware { "GPU" } else { "CPU" }
}

/// The things to do with a saved password besides typing it.
fn login_items(menu: PopupMenu, view: &WeakEntity<Goshview>) -> PopupMenu {
    let (change, forget) = (view.clone(), view.clone());
    menu.item(
        PopupMenuItem::new("Change password…").on_click(move |_, window, cx| {
            let _ = change.update(cx, |this, cx| {
                this.control(window, cx, |this, window, cx| this.ask_login(window, cx))
            });
        }),
    )
    .item(
        PopupMenuItem::new("Forget password").on_click(move |_, window, cx| {
            let _ = forget.update(cx, |this, cx| {
                this.control(window, cx, |this, _, cx| this.forget_login(cx))
            });
        }),
    )
}

/// Whether the keyboard is the window's for now, because a menu or a dialog of
/// its own is open.
fn keys_are_the_windows(window: &mut Window, cx: &mut Context<Goshview>) -> bool {
    window.has_active_dialog(cx)
        || window
            .context_stack()
            .iter()
            // The name GoshUI's menus have.
            .any(|context| context.contains("GoshMenu"))
}

impl Goshview {
    /// Sends on the raw keys that have arrived.
    fn collect_keys(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let keys = self.keyboard.poll();
        let local = keys_are_the_windows(window, cx);
        let Some(session) = self.session() else {
            return;
        };
        for event in keys {
            match event {
                // A release is passed on whatever is open, so that nothing
                // stays held on the host.
                KeyEvent::Key { code, down } if !(down && local) => session.key(code, down),
                KeyEvent::Key { .. } => {}
                KeyEvent::Lost if !session.is_typing() => session.release_keys(),
                KeyEvent::Lost => {}
            }
        }
    }

    /// A keystroke while sessions are open. `true` keeps the window from
    /// acting on it.
    pub fn session_keystroke(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        if keys_are_the_windows(window, cx) {
            // What is typed into a menu or a dialog is not for the host.
            drop(self.keyboard.poll());
            return false;
        }
        let Some(shown) = self.shown() else {
            // On the pages, the tabs can be gone back to.
            return self.tab_chord(keystroke, window, cx);
        };
        if ["q", "f", "t", "n", "p", "k"]
            .iter()
            .any(|key| chord(keystroke, key))
        {
            // The last key of the chord is the window's, not the host's, and
            // what led up to it is let go there.
            drop(self.keyboard.poll());
            if let Some(session) = self.session() {
                session.stop_typing();
                session.release_keys();
            }
            if chord(keystroke, "k") {
                self.type_login(window, cx);
            } else if chord(keystroke, "q") {
                self.close_tab(shown, None, window, cx);
            } else if chord(keystroke, "f") {
                window.toggle_fullscreen();
            } else if chord(keystroke, "t") {
                self.show_pages(window, cx);
            } else {
                self.tab_chord(keystroke, window, cx);
            }
        } else if self.keyboard.is_raw() {
            self.collect_keys(window, cx);
        } else if let Some(code) = code_for_key_name(&keystroke.key)
            && let Some(session) = self.session()
        {
            session.key(code, true);
        }
        true
    }

    /// Goes to the next or the previous tab. `true` if `keystroke` asked for it.
    fn tab_chord(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let forward = chord(keystroke, "n");
        let count = self.tabs.len();
        if count == 0 || !(forward || chord(keystroke, "p")) {
            return false;
        }
        let now = self
            .shown()
            .and_then(|id| self.tabs.iter().position(|session| session.id == id));
        let next = match now {
            Some(at) if forward => (at + 1) % count,
            Some(at) => (at + count - 1) % count,
            None if forward => 0,
            None => count - 1,
        };
        if let Some(id) = self.tabs.get(next).map(|session| session.id) {
            self.show_tab(id, window, cx);
        }
        true
    }

    fn key_up(&mut self, event: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.keyboard.is_raw() {
            self.collect_keys(window, cx);
        } else if let Some(code) = code_for_key_name(&event.keystroke.key)
            && let Some(session) = self.session()
        {
            session.key(code, false);
        }
    }

    fn modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.keyboard.is_raw() {
            self.collect_keys(window, cx);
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

    pub fn session_event(
        &mut self,
        id: u64,
        event: Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let events = self.events_for(id);
        // What a hidden host sends of its own accord leaves the clipboard alone.
        let shown = self.shown() == Some(id);
        // What an abandoned attempt sends finds no tab.
        let Some(session) = self.tab(id) else {
            return;
        };
        let mut end = None;
        match event {
            Event::Video(VideoEvent::Picture) => {
                session.take_picture();
                // A window that is not redrawn, minimised say, would keep them.
                if session.old.len() > 2 {
                    session.drop_old_pictures(window);
                }
            }
            Event::Video(VideoEvent::KeyframeNeeded) => {
                if let Some(call) = &session.call {
                    call.request_keyframe();
                }
            }
            Event::Video(VideoEvent::Retry(mode)) => {
                self.retry_video(id, mode, window, cx);
                return;
            }
            Event::Video(VideoEvent::Failed(why)) => end = Some(why),
            Event::Rtc(ViewerEvent::Disconnected) => {
                end = Some("The host ended the session".into());
            }
            Event::Rtc(ViewerEvent::Message { data, .. }) => match HostMessage::decode(&data) {
                Some(HostMessage::CursorShape { cursor }) => {
                    session.cursor = cursor_style(&cursor);
                }
                Some(HostMessage::ClipboardText { text }) if shown => {
                    session.offered.clear();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                // Not fetched until asked for: they may be large.
                Some(HostMessage::ClipboardFiles { files }) => {
                    let count = match files.len() {
                        1 => "a file".to_owned(),
                        count => format!("{count} files"),
                    };
                    session.offered = files;
                    session.say(format!(
                        "The host copied {count}: Get clipboard saves them to Downloads"
                    ));
                }
                Some(HostMessage::ClipboardRich) => session.offered.clear(),
                Some(HostMessage::ClipboardTextFetch) if shown => {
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
            Event::Offered(offered) => session.save_files(offered, events),
            Event::Transferred(outcome) => {
                session.transfer = None;
                session.say(outcome);
            }
            Event::Sending(sent) => session.take_what_is_sent(sent, events),
        }
        if let Some(why) = end {
            self.close_tab(id, Some(why), window, cx);
        }
    }

    fn pointer_move(&mut self, event: &MouseMoveEvent) {
        let Some(session) = self.session() else {
            return;
        };
        let fit = fit(session.area, session.size);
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

    fn pointer_button(&mut self, button: MouseButton, down: bool, at: Point<Pixels>) {
        let Some(session) = self.session() else {
            return;
        };
        let fit = fit(session.area, session.size);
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

    fn scroll(&mut self, event: &ScrollEvent) {
        let Some(session) = self.session() else {
            return;
        };
        let fit = fit(session.area, session.size);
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

    /// Does what a control of the header asks, and gives the keys back to the
    /// host.
    fn control(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        run: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>),
    ) {
        window.focus(&self.session_focus, cx);
        run(self, window, cx);
        cx.notify();
    }

    fn toggle_sound(&mut self, cx: &mut Context<Self>) {
        if let Some((session, events)) = self.shown_session() {
            let on = session.toggle_sound(events);
            self.set_muted(!on, cx);
        }
    }

    fn send_clipboard(&mut self, cx: &mut Context<Self>) {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        let Some((session, events)) = self.shown_session() else {
            return;
        };
        match text {
            Some(text) => session.in_background(events, move |host, _| {
                host.set_clipboard(&text)?;
                Ok(Some(Event::Notice("Sent your clipboard".into())))
            }),
            None => session.say("Your clipboard has no text"),
        }
    }

    /// Fetches what the host has copied: its text onto the clipboard here,
    /// its files into the Downloads folder.
    fn get_clipboard(&mut self) {
        let Some((session, events)) = self.shown_session() else {
            return;
        };
        // An original host said so itself when files were copied. They stay
        // on offer for as long as they are what it has copied.
        if !session.offered.is_empty() {
            let offered = session.offered.clone();
            session.save_files(offered, events);
            return;
        }
        session.in_background(events, |host, _| {
            let contents = host.clipboard_contents()?;
            Ok(Some(match contents.files.is_empty() {
                true => Event::Clipboard(contents.text),
                false => Event::Offered(contents.files),
            }))
        });
    }

    /// Asks which files to send, or stops the ones on their way.
    fn choose_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((session, _)) = self.shown_session() else {
            return;
        };
        if session.stop_files() {
            return;
        }
        let id = session.id;
        let chosen = FileDialog::new().multiple().open(cx);
        cx.spawn_in(window, async move |this, cx| {
            let chosen = chosen.await;
            let _ = this.update(cx, |this, cx| {
                let events = this.events_for(id);
                let Some(session) = this.tab(id) else {
                    return;
                };
                match chosen {
                    Ok(Some(chosen)) => {
                        if !chosen.refused.is_empty() {
                            session.say("Some of those files cannot be read");
                        }
                        session.send_files(chosen.files, events);
                    }
                    Ok(None) => {}
                    // No file chooser on this desktop: dropping still works.
                    Err(error) => session.say(format!(
                        "{error}. Files dropped on the picture are sent too."
                    )),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Sends what was dropped on the picture.
    fn drop_files(&mut self, dropped: &ExternalPaths, cx: &mut Context<Self>) {
        if let Some((session, events)) = self.shown_session() {
            session.send_files(dropped.paths().to_vec(), events);
            cx.notify();
        }
    }

    fn displays(&mut self, cx: &mut Context<Self>) -> Option<Displays> {
        let session = self.session()?;
        if session.displays.len() < 2 {
            return None;
        }
        let ids: Vec<String> = session.displays.iter().map(|d| d.id.clone()).collect();
        let shown = ids
            .iter()
            .position(|id| *id == session.display_id)
            .unwrap_or(0);
        let names = session.displays.iter().map(|d| d.name.clone()).collect();
        let view = cx.weak_entity();
        let choose = move |index: usize, window: &mut Window, cx: &mut App| {
            let Some(id) = ids.get(index).cloned() else {
                return;
            };
            let _ = view.update(cx, |this, cx| {
                this.control(window, cx, |this, _, _| {
                    if let Some((session, events)) = this.shown_session() {
                        session.switch_to(events, id);
                    }
                });
            });
        };
        Some(Displays {
            names,
            shown,
            choose: Rc::new(choose),
        })
    }

    fn header(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let room = Room::of(
            window.viewport_size().width / scaled_px(1., cx),
            matches!(window.window_decorations(), Decorations::Client { .. }),
        );
        let displays = self.displays(cx);
        let Some(session) = self.session() else {
            return div().into_any_element();
        };
        let status = session.line();
        let state = (window.is_fullscreen(), session.transfer.is_some());
        let sound = session.sound.is_on();
        let (name, origin) = (session.name.clone(), session.origin.clone());
        let saved = self.config.logins.contains(&origin);
        let mut header = Header::new(name).title_bar();
        match displays.clone().filter(|_| !room.folded) {
            // Side by side when there are few of them and words fit.
            Some(displays) if room.words && displays.names.len() < 4 => {
                header = header.start(displays.switcher());
            }
            Some(displays) => {
                header = header.start(
                    IconButton::new("display-menu", CarbonIcon::Screen, "Display of the host")
                        .dropdown_menu(move |menu, _, _| displays.items(menu)),
                );
            }
            None => {}
        }
        // At the start, which is cut when the room runs out; the controls at the
        // end never are.
        if room.status {
            header = header.start(
                readable("status", status)
                    .min_w_0()
                    .truncate()
                    .ml(scaled(16.)),
            );
        }

        // With words where there is room, as icons where there is none.
        let control = |id: &'static str,
                       label: &'static str,
                       icon: CarbonIcon,
                       kind: ButtonKind,
                       run: Run,
                       cx: &mut Context<Self>|
         -> AnyElement {
            let press = cx.listener(move |this, _, window, cx| this.control(window, cx, run));
            if room.words {
                Button::new(id, label)
                    .kind(kind)
                    .size(ControlSize::Small)
                    .on_click(press)
                    .into_any_element()
            } else {
                IconButton::new(id, icon, label)
                    .kind(kind)
                    .on_click(press)
                    .into_any_element()
            }
        };
        header = header.end(control(
            "sound",
            if sound { "Sound on" } else { "Sound off" },
            CarbonIcon::VolumeUp,
            if sound {
                ButtonKind::Tertiary
            } else {
                ButtonKind::Ghost
            },
            |this, _, cx| this.toggle_sound(cx),
            cx,
        ));
        let password = if saved {
            "Type password"
        } else {
            "Save password"
        };
        if !room.folded {
            header = header.end(control(
                "login",
                password,
                CarbonIcon::Locked,
                ButtonKind::Ghost,
                |this, window, cx| this.type_login(window, cx),
                cx,
            ));
            if saved {
                let view = cx.weak_entity();
                header = header.end(
                    IconButton::new("login-more", CarbonIcon::ChevronDown, "Saved password")
                        .dropdown_menu(move |menu, _, _| login_items(menu, &view)),
                );
            }
        }
        if room.folded {
            let view = cx.weak_entity();
            let less_used =
                LESS_USED.map(|(id, label, icon, run)| (now(state, id, label, icon).0, run));
            header = header.end(
                IconButton::new("more", CarbonIcon::OverflowMenuVertical, "More actions")
                    .dropdown_menu(move |mut menu, _, _| {
                        if let Some(displays) = &displays {
                            menu = displays.items(menu).separator();
                        }
                        let typed = view.clone();
                        menu = menu.item(PopupMenuItem::new(password).on_click(
                            move |_, window, cx| {
                                let _ = typed.update(cx, |this, cx| {
                                    this.control(window, cx, |this, window, cx| {
                                        this.type_login(window, cx)
                                    })
                                });
                            },
                        ));
                        if saved {
                            menu = login_items(menu, &view);
                        }
                        for (label, run) in less_used {
                            let view = view.clone();
                            menu = menu.item(PopupMenuItem::new(label).on_click(
                                move |_, window, cx| {
                                    let _ =
                                        view.update(cx, |this, cx| this.control(window, cx, run));
                                },
                            ));
                        }
                        let view = view.clone();
                        menu.separator()
                            .item(
                                PopupMenuItem::new("New tab").on_click(move |_, window, cx| {
                                    let _ = view.update(cx, |this, cx| this.show_pages(window, cx));
                                }),
                            )
                    }),
            );
        } else {
            for (id, label, icon, run) in LESS_USED {
                let (label, icon) = now(state, id, label, icon);
                header = header.end(control(id, label, icon, ButtonKind::Ghost, run, cx));
            }
            header = header.end(
                IconButton::new("new-tab", CarbonIcon::Add, "New tab")
                    .on_click(cx.listener(|this, _, window, cx| this.show_pages(window, cx))),
            );
        }
        header = header.end(control(
            "disconnect",
            "Disconnect",
            CarbonIcon::Close,
            ButtonKind::DangerGhost,
            |this, window, cx| {
                if let Some(id) = this.shown() {
                    this.close_tab(id, None, window, cx);
                }
            },
            cx,
        ));
        header.into_any_element()
    }

    /// The host's picture, and the pointer over it.
    fn screen(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(session) = self.session() else {
            return div().into_any_element();
        };
        let (image, picture_size, cursor) = (session.picture.clone(), session.size, session.cursor);
        let view = cx.entity();
        let picture = canvas(
            move |bounds, _, cx| {
                view.update(cx, |this, _| {
                    if let Some(session) = this.session() {
                        session.area = bounds;
                    }
                });
                fit(bounds, picture_size)
            },
            move |_, fit, window, _| {
                if let Some(image) = image {
                    let bounds = Bounds {
                        origin: point(px(fit.left), px(fit.top)),
                        size: size(px(fit.width), px(fit.height)),
                    };
                    // Fails only for a picture GPUI cannot hold: none is drawn.
                    let _ = window.paint_image(bounds, bounds, Corners::default(), image, 0, false);
                }
            },
        )
        .size_full();
        // Black around the picture in every theme, as any player has it.
        let mut screen = div()
            .id("screen")
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(black())
            .cursor(cursor)
            .child(picture);
        for which in BUTTONS {
            screen = screen
                .on_mouse_down(
                    which,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        window.focus(&this.session_focus, cx);
                        this.pointer_button(which, true, event.position);
                    }),
                )
                .on_mouse_up(
                    which,
                    cx.listener(move |this, event: &MouseUpEvent, _, _| {
                        this.pointer_button(which, false, event.position);
                    }),
                )
                .on_mouse_up_out(
                    which,
                    cx.listener(move |this, event: &MouseUpEvent, _, _| {
                        this.pointer_button(which, false, event.position);
                    }),
                );
        }
        screen
            .on_drop(cx.listener(|this, dropped: &ExternalPaths, _, cx| {
                this.drop_files(dropped, cx);
            }))
            .on_mouse_move(cx.listener(|this, event, _, _| this.pointer_move(event)))
            .on_scroll(cx.listener(|this, event, _, _| this.scroll(event)))
            .into_any_element()
    }

    pub fn session_view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let header = self.header(window, cx);
        // With one session there is nothing to choose between.
        let tabs = (self.tabs.len() > 1).then(|| self.tab_strip(cx));
        let screen = self.screen(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .key_context("Session")
            .track_focus(&self.session_focus)
            // Before any control can take the release of a key for a press.
            .capture_key_up(cx.listener(|this, event, window, cx| {
                this.key_up(event, window, cx);
                cx.stop_propagation();
            }))
            .on_modifiers_changed(cx.listener(|this, event, window, cx| {
                this.modifiers_changed(event, window, cx);
            }))
            .child(header)
            .children(tabs)
            .child(screen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_windows_own_buttons_take_room_from_the_header() {
        assert!(Room::of(1100., false).words);
        assert!(!Room::of(1100., true).words);
        assert!(Room::of(1280., true).words);
        assert!(!Room::of(500., false).folded);
        assert!(Room::of(500., true).folded);
        assert!(Room::of(360., false).folded);
        assert!(!Room::of(360., false).status);
    }
}
