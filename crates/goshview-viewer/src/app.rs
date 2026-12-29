//! The window: choosing a host, then the session with it.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedSender};
use goshview_client::discover::{self, Machine, Machines, Unavailable};
use goshview_client::{Address, Call, CallOptions, Host};
use goshview_proto::api;
use goshview_rtc::session::ViewerEvent;
use gpui::{
    AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, Window, div, prelude::*,
    px, rgb,
};

use crate::config::{self, Config, Recent};
use crate::keyboard::Keyboard;
use crate::session::Session;
use crate::share::{Share, ago};
use crate::sound::Sound;
use crate::text::{FieldEvent, TextField};
use crate::ui::{button, row};
use crate::video::{Video, VideoEvent};

/// How often the list of machines is refreshed while it is on show.
const LOOK_EVERY: Duration = Duration::from_secs(30);

/// A session that has been set up.
pub struct Connected {
    pub host: Arc<Host>,
    pub call: Call,
    pub video: Video,
    pub sound: Sound,
    /// The session was set up to carry sound.
    pub has_audio: bool,
    pub name: String,
    pub displays: Vec<api::Display>,
    pub display_id: String,
}

/// What happens off the interface's thread.
pub enum Event {
    Dialed(Result<Box<Connected>, Failure>),
    Rtc(ViewerEvent),
    Video(VideoEvent),
    /// Text from the host's clipboard.
    Clipboard(String),
    /// Something to tell the person.
    Notice(String),
    Switched(String),
    /// The host's answer to an offer that asked for sound.
    AudioAnswer(Result<String, String>),
    Displays(Vec<api::Display>),
    /// Who on the network shares their screen.
    Machines(Result<Machines, Unavailable>),
}

#[derive(Default)]
pub struct Failure {
    pub message: String,
    pub needs_token: bool,
    pub needs_password: bool,
    /// The password that was sent is not the host's.
    pub wrong_password: bool,
}

/// Sends events to the window, marked with the attempt they belong to, so that
/// what a session left behind is not taken for the next one's.
#[derive(Clone)]
pub struct Events {
    pub attempt: u64,
    sender: UnboundedSender<(u64, Event)>,
}

impl Events {
    pub fn send(&self, event: Event) {
        // Fails once the window is gone, when nothing matters any more.
        let _ = self.sender.unbounded_send((self.attempt, event));
    }
}

enum Screen {
    Choose,
    Dialing(String),
    Session(Box<Session>),
}

pub struct Root {
    config: Config,
    config_path: Option<PathBuf>,
    address: Entity<TextField>,
    token: Entity<TextField>,
    password: Entity<TextField>,
    /// The host that asked for a password, which is when the field for it is
    /// shown. What is typed there goes to no other.
    asking: Option<String>,
    screen: Screen,
    message: Option<String>,
    attempt: u64,
    sender: UnboundedSender<(u64, Event)>,
    /// What was typed for the attempt under way, remembered if it succeeds.
    pending: Option<Recent>,
    /// The password that attempt may send.
    pending_password: Option<String>,
    /// Sharing this computer, and what its host knows of the others.
    share: Entity<Share>,
    /// The last answer to who is on the network.
    machines: Option<Result<Machines, Unavailable>>,
    looking: bool,
    pub keyboard: Keyboard,
    pub focus: FocusHandle,
}

/// Connects to a host and starts a session. Blocks.
fn dial(
    address: Address,
    password: Option<String>,
    client_id: String,
    muted: bool,
    events: Events,
) -> Result<Box<Connected>, Failure> {
    let failure = |error: goshview_client::Error| Failure {
        needs_token: error.needs_token(),
        needs_password: error.needs_password(),
        wrong_password: error.wrong_password(),
        message: error.to_string(),
    };
    let host = Arc::new(Host::new(address));
    let status = host.connect_with(password.as_deref()).map_err(failure)?;
    let ours = goshview_proto::desktop::session();
    if status.same_device || ours.is_some_and(|ours| ours == status.desktop_session) {
        return Err(Failure {
            message: "That host shares this very screen. Viewing it from here would send \
                      your keys and pointer round in a loop."
                .into(),
            ..Failure::default()
        });
    }
    let display_id = status
        .displays
        .iter()
        .find(|d| d.primary)
        .or(status.displays.first())
        .map(|d| d.id.clone())
        .ok_or_else(|| Failure {
            message: "The host has no display to share".into(),
            ..Failure::default()
        })?;
    let report = events.clone();
    let video =
        Video::start(move |event| report.send(Event::Video(event))).map_err(|error| Failure {
            message: error.to_string(),
            ..Failure::default()
        })?;
    let sound = Sound::default();
    if !muted {
        turn_sound_on(&sound, events.clone());
    }
    let options = CallOptions {
        display_id: display_id.clone(),
        client_id,
        audio: !muted,
        show_cursor: false,
        ..CallOptions::default()
    };
    let decoder = video.clone();
    let speaker = sound.clone();
    let call = Call::start(Arc::clone(&host), &options, move |event| match event {
        ViewerEvent::Video(unit) => decoder.push(unit),
        ViewerEvent::Audio {
            opus, after_loss, ..
        } => speaker.push(opus, after_loss),
        other => events.send(Event::Rtc(other)),
    })
    .map_err(failure)?;
    Ok(Box::new(Connected {
        host,
        call,
        video,
        sound,
        has_audio: !muted,
        name: status.name,
        displays: status.displays,
        display_id,
    }))
}

/// Starts playing the host's sound, saying so if it cannot.
pub fn turn_sound_on(sound: &Sound, events: Events) {
    let report = events.clone();
    let started = sound.turn_on(move |why| report.send(Event::Notice(format!("No sound: {why}"))));
    if let Err(error) = started {
        events.send(Event::Notice(format!("No sound: {error}")));
    }
}

/// Ends a session without keeping the window waiting for the host.
pub fn hang_up(call: Call) {
    thread::spawn(move || {
        // If the host cannot be told, it notices the silence.
        let _ = call.end();
    });
}

impl Root {
    pub fn new(start: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config_path = config::path();
        let config = Config::load(config_path.as_deref());
        let address = cx.new(|cx| TextField::new("host.tailnet.ts.net or 192.168.1.5", cx));
        let token = cx.new(|cx| TextField::new("Token (direct network only)", cx));
        let password = cx.new(|cx| TextField::new("Password", cx));
        let (address_focus, token_focus) = (address.focus_handle(cx), token.focus_handle(cx));
        address.update(cx, |field, _| field.next = Some(token_focus));
        token.update(cx, |field, _| field.next = Some(address_focus.clone()));
        password.update(cx, |field, _| {
            field.secret = true;
            field.next = Some(address_focus.clone());
        });
        for field in [&address, &token, &password] {
            cx.subscribe_in(field, window, |this, _, _: &FieldEvent, window, cx| {
                this.submit(window, cx);
            })
            .detach();
        }
        if let Some(recent) = config.recent.first() {
            address.update(cx, |field, cx| field.set(recent.address.clone(), cx));
            let saved = recent.token.clone().unwrap_or_default();
            token.update(cx, |field, cx| field.set(saved, cx));
        }

        let share = cx.new(Share::new);
        cx.observe(&share, |_, _, cx| cx.notify()).detach();

        let (sender, mut receiver) = mpsc::unbounded::<(u64, Event)>();
        cx.spawn_in(window, async move |this, cx| {
            while let Some((attempt, event)) = receiver.next().await {
                let alive = this.update_in(cx, |this, window, cx| {
                    this.handle(attempt, event, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Without raw keys, nothing else says that held keys were let go.
        cx.observe_window_activation(window, |this, window, _| {
            if !window.is_window_active()
                && let Some(session) = this.session()
            {
                session.release_keys();
            }
        })
        .detach();

        window.focus(&address_focus, cx);
        let mut root = Self {
            config,
            config_path,
            address,
            token,
            password,
            asking: None,
            screen: Screen::Choose,
            message: None,
            attempt: 0,
            sender,
            pending: None,
            pending_password: None,
            share,
            machines: None,
            looking: false,
            keyboard: Keyboard::default(),
            focus: cx.focus_handle(),
        };
        if let Some(start) = start {
            root.address.update(cx, |field, cx| field.set(start, cx));
            root.submit(window, cx);
        }
        root.look();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LOOK_EVERY).await;
                let alive = this.update(cx, |this, _| {
                    if matches!(this.screen, Screen::Choose) {
                        this.look();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        root
    }

    /// Finds out who on the network shares their screen.
    fn look(&mut self) {
        if std::mem::replace(&mut self.looking, true) {
            return;
        }
        let events = self.events();
        thread::spawn(move || events.send(Event::Machines(discover::machines())));
    }

    fn connect_to(&mut self, machine: &Machine, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.screen, Screen::Choose) {
            return;
        }
        let address = machine.address.clone();
        self.address.update(cx, |field, cx| field.set(address, cx));
        // Tailscale says who we are, so no token.
        self.token
            .update(cx, |field, cx| field.set(String::new(), cx));
        self.submit(window, cx);
    }

    pub fn events(&self) -> Events {
        Events {
            attempt: self.attempt,
            sender: self.sender.clone(),
        }
    }

    pub fn session(&mut self) -> Option<&mut Session> {
        match &mut self.screen {
            Screen::Session(session) => Some(session),
            _ => None,
        }
    }

    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.screen, Screen::Choose) {
            return;
        }
        let typed = self.address.read(cx).content.clone();
        let mut address = match Address::parse(&typed) {
            Ok(address) => address,
            Err(error) => {
                self.message = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let token = self.token.read(cx).content.trim().to_owned();
        if !token.is_empty() {
            address.token = Some(token);
        }
        // A password typed for one host is not for another.
        let origin = address.origin();
        if self.asking.as_ref().is_some_and(|asking| *asking != origin) {
            self.stop_asking(cx);
        }
        let typed = self
            .asking
            .as_ref()
            .map(|_| self.password.read(cx).content.clone())
            .filter(|typed| !typed.is_empty());
        let password = typed.or_else(|| self.config.passwords.get(&origin).cloned());
        self.pending_password = password.clone();
        // The token is kept apart, so that the address is safe to show.
        self.pending = Some(Recent {
            address: origin,
            token: address.token.clone(),
        });
        self.attempt += 1;
        self.message = None;
        self.screen = Screen::Dialing(address.host.clone());
        let events = self.events();
        let client_id = self.config.client_id.clone();
        let muted = self.config.muted;
        thread::spawn(move || {
            let result = dial(address, password, client_id, muted, events.clone());
            events.send(Event::Dialed(result));
        });
        cx.notify();
    }

    fn handle(&mut self, attempt: u64, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        // The list of machines belongs to no one attempt.
        if let Event::Machines(machines) = event {
            self.looking = false;
            self.machines = Some(machines);
            cx.notify();
            return;
        }
        if attempt != self.attempt {
            if let Event::Dialed(Ok(stale)) = event {
                hang_up(stale.call);
            }
            return;
        }
        match event {
            Event::Dialed(Ok(connected)) => {
                if let Some(recent) = self.pending.take() {
                    if let Some(password) = self.pending_password.take()
                        && connected.host.used_password()
                    {
                        self.config
                            .passwords
                            .insert(recent.address.clone(), password);
                    }
                    self.config.remember(recent);
                    self.save_config();
                }
                self.stop_asking(cx);
                self.share.update(cx, |share, _| share.visible = false);
                let session = Session::new(*connected, window, cx);
                self.screen = Screen::Session(Box::new(session));
                self.keyboard.start(window);
                // Whatever was typed before now, a token perhaps, is not for
                // the host.
                drop(self.keyboard.poll());
                window.focus(&self.focus, cx);
            }
            Event::Dialed(Err(failure)) => {
                eprintln!("goshview: cannot connect: {}", failure.message);
                self.screen = Screen::Choose;
                self.pending_password = None;
                if failure.needs_password
                    && let Some(recent) = &self.pending
                {
                    let origin = recent.address.clone();
                    // Kept, a wrong one would be sent again and again.
                    if failure.wrong_password && self.config.passwords.remove(&origin).is_some() {
                        self.save_config();
                    }
                    self.stop_asking(cx);
                    self.asking = Some(origin);
                } else {
                    self.stop_asking(cx);
                }
                let field = if failure.needs_password {
                    &self.password
                } else if failure.needs_token {
                    &self.token
                } else {
                    &self.address
                };
                let focus = field.focus_handle(cx);
                window.focus(&focus, cx);
                self.message = Some(failure.message);
            }
            event => self.session_event(event, window, cx),
        }
        cx.notify();
    }

    /// Hides the password field, forgetting what was typed there.
    fn stop_asking(&mut self, cx: &mut Context<Self>) {
        self.asking = None;
        self.password
            .update(cx, |field, cx| field.set(String::new(), cx));
    }

    fn save_config(&self) {
        if let Some(path) = &self.config_path
            && let Err(error) = self.config.save(path)
        {
            eprintln!("goshview: cannot save settings: {error}");
        }
    }

    /// Whether to ask hosts for their sound, now and from now on.
    pub fn set_muted(&mut self, muted: bool) {
        self.config.muted = muted;
        self.save_config();
    }

    /// Leaves the session or gives up connecting.
    pub fn leave(&mut self, why: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.attempt += 1;
        if let Screen::Session(session) = std::mem::replace(&mut self.screen, Screen::Choose) {
            session.close(window);
        }
        self.message = why;
        self.share.update(cx, |share, _| share.visible = true);
        self.look();
        let focus = self.address.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// The machines found, one to a row, each connecting when clicked.
    fn machine_list(&self, cx: &mut Context<Self>) -> gpui::Div {
        let note = |text: String| div().text_color(rgb(0x9ca3af)).child(text);
        let rows = match &self.machines {
            None => vec![note("Looking…".into()).into_any_element()],
            Some(Err(why)) => vec![note(why.to_string()).into_any_element()],
            Some(Ok(machines)) if machines.found.is_empty() => {
                let why = match machines.asked {
                    0 => "No other computer is online.".into(),
                    1 => "The one other computer online is not sharing its screen.".into(),
                    n => format!("None of the {n} computers online is sharing its screen."),
                };
                vec![note(why).into_any_element()]
            }
            Some(Ok(machines)) => machines
                .found
                .iter()
                .enumerate()
                .map(|(index, machine)| {
                    let system = match machine.os.as_str() {
                        "linux" => "Linux",
                        "windows" => "Windows",
                        other => other,
                    };
                    let mut detail = if machine.viewing {
                        format!("{system} · connected")
                    } else {
                        system.to_owned()
                    };
                    if let Some(reach) = self.reach(machine, cx) {
                        detail = format!("{detail} · {reach}");
                    }
                    let machine_clicked = machine.clone();
                    let link = machine.address.clone();
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            row(("machine", index), machine.name.clone(), detail)
                                .flex_1()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.connect_to(&machine_clicked, window, cx);
                                })),
                        )
                        .child(button(("link", index), "Copy", false).on_click(cx.listener(
                            move |_, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                            },
                        )))
                        .into_any_element()
                })
                .collect(),
        };
        let share = self.share.read(cx);
        let woke = share.woke.clone();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let asleep: Vec<_> = share
            .peers
            .iter()
            .filter(|peer| !peer.available && peer.can_wake)
            .cloned()
            .collect();
        let asleep = asleep.into_iter().enumerate().map(|(index, peer)| {
            let id = peer.id.clone();
            let seen = peer.last_seen.as_deref().and_then(|seen| ago(seen, now));
            let detail = match seen {
                Some(ago) => format!("offline · {ago}"),
                None => "offline".to_owned(),
            };
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_3()
                .py_2()
                .rounded_md()
                .border_1()
                .border_color(rgb(0x2b2f3a))
                .child(peer.name)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(note(detail))
                        .child(button(("wake", index), "Wake", false).on_click(cx.listener(
                            move |this, _, _, cx| {
                                let id = id.clone();
                                this.share.update(cx, |share, cx| share.wake(id, cx));
                            },
                        ))),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child("Machines on your network")
                    .child(
                        button(
                            "refresh",
                            if self.looking {
                                "Looking…"
                            } else {
                                "Refresh"
                            },
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.look();
                            cx.notify();
                        })),
                    ),
            )
            .children(rows)
            .children(asleep)
            .children(woke.map(|(said, bad)| {
                div()
                    .text_color(rgb(if bad { 0xf08080 } else { 0x9ca3af }))
                    .child(said)
            }))
    }

    /// How long a machine takes to answer, and whether by way of a relay.
    fn reach(&self, machine: &Machine, cx: &Context<Self>) -> Option<String> {
        let peers = &self.share.read(cx).peers;
        let peer = peers
            .iter()
            .find(|peer| peer.available && peer.url == machine.address)?;
        let latency = peer.latency_ms.map(|ms| format!("{ms} ms"));
        let relay = match peer.network_path.as_deref() {
            Some("peer-relay") => Some("peer relay".to_owned()),
            Some(path) => path
                .strip_prefix("relay:")
                .map(|region| format!("relay ({region})")),
            None => None,
        };
        let parts: Vec<String> = latency.into_iter().chain(relay).collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn chooser(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dialing = match &self.screen {
            Screen::Dialing(host) => Some(host.clone()),
            _ => None,
        };
        let machines = self.machine_list(cx);
        let recent = self
            .config
            .recent
            .iter()
            .enumerate()
            .map(|(index, recent)| {
                let chosen = recent.clone();
                button(("recent", index), recent.address.clone(), false).on_click(cx.listener(
                    move |this, _, window, cx| {
                        let chosen = chosen.clone();
                        this.address
                            .update(cx, |field, cx| field.set(chosen.address, cx));
                        this.token.update(cx, |field, cx| {
                            field.set(chosen.token.unwrap_or_default(), cx)
                        });
                        this.submit(window, cx);
                    },
                ))
            })
            .collect::<Vec<_>>();
        // Above the list, so that it is seen wherever the click was.
        let progress = dialing.map(|host| {
            div()
                .flex()
                .gap_3()
                .items_center()
                .child(format!("Connecting to {host}…"))
                .child(
                    button("cancel", "Cancel", false)
                        .on_click(cx.listener(|this, _, window, cx| this.leave(None, window, cx))),
                )
        });
        // Next to the message, where someone who clicked a machine is looking.
        let password = self.asking.is_some().then(|| {
            div()
                .flex()
                .gap_2()
                .items_center()
                .child(self.password.clone())
                .child(
                    button("unlock", "Connect", true)
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                )
        });
        let title = div()
            .flex()
            .items_end()
            .gap_3()
            .child(div().text_2xl().child("goshview"))
            .child(
                div()
                    .text_color(rgb(0x6b7280))
                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
            );
        let connect = div()
            .w(px(440.))
            .flex_none()
            .flex()
            .flex_col()
            .gap_3()
            .child(title)
            .children(progress)
            .children(
                self.message
                    .clone()
                    .map(|message| div().text_color(rgb(0xf08080)).child(message)),
            )
            .children(password)
            .child(machines)
            .child(
                div()
                    .pt_3()
                    .text_color(rgb(0x9ca3af))
                    .child("Or type an address"),
            )
            .child(self.address.clone())
            .child(self.token.clone())
            .child(
                div().flex().child(
                    button("connect", "Connect", true)
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                ),
            )
            .children(
                (!self.config.recent.is_empty())
                    .then(|| div().pt_3().text_color(rgb(0x9ca3af)).child("Recent")),
            )
            .child(div().flex().flex_col().gap_2().children(recent));
        div().id("chooser").size_full().overflow_y_scroll().child(
            div()
                .flex()
                .flex_wrap()
                .justify_center()
                .items_start()
                .gap_6()
                .px_4()
                .py_8()
                .child(connect)
                .child(div().w(px(380.)).flex_none().child(self.share.clone())),
        )
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &mut self.screen {
            Screen::Session(session) => {
                session.drop_old_pictures(window);
                self.session_view(window, cx).into_any_element()
            }
            _ => self.chooser(cx).into_any_element(),
        };
        div()
            .size_full()
            .bg(rgb(0x1b1e25))
            .text_color(rgb(0xe5e7eb))
            .text_size(px(14.))
            .child(body)
    }
}
