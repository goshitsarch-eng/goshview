//! The window: its frame, the three pages, the open sessions in their tabs, and
//! what moves between them.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedSender};
use goshui::controls::{Field, IconButton, Modal, ModalSize, Status, TabKind, Tabs};
use goshui::desktop::{AboutDialog, Command, Commands, Notice, NotificationCenter, ToastLayer};
use goshui::kit::component::input::{InputEvent, InputState};
use goshui::kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, Keystroke, ParentElement as _, Pixels, Render, SharedString, Size, Styled as _,
    Subscription, Task, Window, actions, div,
};
use goshui::platform::{Autosave, AutosaveEvent, Store, WindowPlace};
use goshui::shell::{AppShell, ShellState, SideNav, StatusBar, shell_state};
use goshui::theme::{CarbonText as _, SCALES, scaled_px, type_style};
use goshui::{ActiveCarbon as _, Carbon, CarbonIcon};
use goshview_client::Address;
use goshview_client::discover::{Machines, Unavailable};

use crate::config::{Config, Recent};
use crate::connect::{Connected, Dial, Event, Events, Failure, hang_up};
use crate::keyboard::Keyboard;
use crate::preferences::{self, Preferences};
use crate::session::{Session, session_keys, session_tasks};
use crate::share::Share;
use crate::system::System;

/// How often the list of machines is refreshed while it is on show.
const LOOK_EVERY: Duration = Duration::from_secs(30);

pub const NAME: &str = "goshview";
const SOURCE: &str = env!("CARGO_PKG_REPOSITORY");

actions!(
    goshview,
    [
        ShowComputers,
        ShowSharing,
        ShowSettings,
        Refresh,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ShowCommands,
        ShowAbout,
        Quit
    ]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Computers,
    Sharing,
    Settings,
}

impl Page {
    const ALL: [(Self, &str, &str, CarbonIcon); 3] = [
        (
            Self::Computers,
            "computers",
            "Computers",
            CarbonIcon::Screen,
        ),
        (
            Self::Sharing,
            "sharing",
            "Share this computer",
            CarbonIcon::Network3,
        ),
        (Self::Settings, "settings", "Settings", CarbonIcon::Settings),
    ];

    fn id(self) -> SharedString {
        Self::ALL
            .iter()
            .find(|(page, ..)| *page == self)
            .map_or("computers", |(_, id, ..)| id)
            .into()
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, name, ..)| *name == id)
            .map(|(page, ..)| *page)
    }
}

pub struct Goshview {
    pub system: Arc<dyn System>,
    pub config: Config,
    config_path: Option<PathBuf>,
    pub preferences: Preferences,
    saved: Option<Entity<Autosave<Preferences>>>,
    shell: Entity<ShellState>,
    commands: Entity<Commands>,
    pub notices: Entity<NotificationCenter>,
    pub page: Page,
    /// The open sessions, in the order of their tabs.
    pub tabs: Vec<Session>,
    /// The session on screen. `None` while the pages are.
    shown: Option<u64>,
    /// The host being connected to.
    pub dialing: Option<String>,
    /// A password to ask for once no session has the keys: what is typed for a
    /// host must not turn into what is sent to another.
    ask_later: Option<(String, Option<String>)>,
    /// Runs while a session is open.
    live: Option<[Task<()>; 2]>,
    pub address: Entity<InputState>,
    pub token: Entity<InputState>,
    pub password: Entity<InputState>,
    /// A password being saved to type on another computer.
    pub login_field: Entity<InputState>,
    /// The host that asked for a password. What is typed for it goes to no
    /// other.
    pub asking: Option<String>,
    /// Why the last attempt did not work.
    pub problem: Option<String>,
    /// The host and token the fields were filled with from memory.
    prefilled: Option<(String, String)>,
    attempt: u64,
    sender: UnboundedSender<(u64, Event)>,
    /// What was typed for the attempt under way, remembered if it succeeds.
    pending: Option<Recent>,
    /// The password that attempt may send.
    pending_password: Option<String>,
    /// The last answer to who is on the network.
    pub found: Option<Result<Machines, Unavailable>>,
    pub looking: bool,
    /// Sharing this computer, and what its host knows of the others.
    pub share: Entity<Share>,
    pub keyboard: Keyboard,
    /// Where the focus is when no control has it, so that shortcuts work.
    focus: FocusHandle,
    /// The focus of a session, whose keys all go to the host.
    pub session_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

/// What the window starts with.
pub struct Setup {
    pub system: Arc<dyn System>,
    /// Where hosts are remembered, if anywhere.
    pub config_path: Option<PathBuf>,
    /// Where the looks of the window are kept, if anywhere.
    pub store: Option<Store>,
    pub preferences: Preferences,
    /// An address to connect to at once.
    pub start: Option<String>,
}

fn input(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<Goshview>,
) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
}

impl Goshview {
    pub fn new(setup: Setup, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Setup {
            system,
            config_path,
            store,
            preferences,
            start,
        } = setup;
        Carbon::apply(preferences.display, cx);
        let config = Config::load(config_path.as_deref());
        let address = input("host.tailnet.ts.net or 192.168.1.5", window, cx);
        let token = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Direct network only")
                .masked(true)
        });
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let login_field = cx.new(|cx| InputState::new(window, cx).masked(true));
        let mut prefilled = None;
        if let Some(recent) = config.recent.first() {
            let host = recent.address.clone();
            let saved = recent.token.clone().unwrap_or_default();
            prefilled = (!saved.is_empty()).then(|| (host.clone(), saved.clone()));
            address.update(cx, |state, cx| state.set_value(host, window, cx));
            token.update(cx, |state, cx| state.set_value(saved, window, cx));
        }

        let notices = cx.new(|_| NotificationCenter::new());
        let share = cx.new(|cx| Share::new(Arc::clone(&system), notices.clone(), window, cx));
        let saved = store.map(|store| Autosave::new(&store, preferences::NAME, cx));
        let mut subscriptions = vec![
            Carbon::follow_system(window),
            cx.observe(&share, |_, _, cx| cx.notify()),
            cx.observe_window_bounds(window, |this, window, cx| this.save_preferences(window, cx)),
            // Without raw keys, nothing else says that held keys were let go.
            cx.observe_window_activation(window, |this, window, _| {
                if !window.is_window_active() {
                    this.release_keys();
                }
            }),
        ];
        if let Some(saved) = &saved {
            subscriptions.push(cx.subscribe(saved, |this, _, event, cx| {
                if let AutosaveEvent::Failed(reason) = event {
                    this.save_failed(reason, cx);
                }
            }));
        }
        for field in [&address, &token] {
            subscriptions.push(
                cx.subscribe_in(field, window, |this, _, event, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.connect(window, cx);
                    }
                }),
            );
        }
        subscriptions.push(session_keys(window, cx));
        subscriptions.push(
            cx.subscribe_in(&address, window, |this, _, event, window, cx| {
                if let InputEvent::Change = event {
                    this.withdraw_token(window, cx);
                }
            }),
        );

        let (sender, mut receiver) = mpsc::unbounded::<(u64, Event)>();
        cx.spawn_in(window, async move |this, cx| {
            while let Some((attempt, event)) = receiver.next().await {
                let alive = this.update_in(cx, |this, window, cx| {
                    this.session_event(attempt, event, window, cx);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        let focus = cx.focus_handle();
        // Ready for an address, so that Enter connects to the last host.
        address.update(cx, |state, cx| state.focus(window, cx));
        // Shortcuts only work while something in the window has the focus.
        subscriptions.push(cx.on_focus_lost(window, |this, window, cx| {
            let to = match this.shown {
                Some(_) => &this.session_focus,
                None => &this.focus,
            };
            window.focus(&to.clone(), cx);
        }));

        let commands = commands(cx);
        let shell = shell_state(window, cx);
        let mut view = Self {
            system,
            config,
            config_path,
            preferences,
            saved,
            shell,
            commands,
            notices,
            page: Page::Computers,
            tabs: Vec::new(),
            shown: None,
            dialing: None,
            ask_later: None,
            live: None,
            address,
            token,
            password,
            login_field,
            asking: None,
            problem: None,
            prefilled,
            attempt: 0,
            sender,
            pending: None,
            pending_password: None,
            found: None,
            looking: false,
            share,
            keyboard: Keyboard::default(),
            focus,
            session_focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        if let Some(start) = start {
            // Without the token of whichever host was used last.
            view.connect_to(start, None, window, cx);
        }
        view.look(cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LOOK_EVERY).await;
                let alive = this.update(cx, |this, cx| {
                    if this.shown.is_none() && this.page == Page::Computers {
                        this.look(cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        view
    }

    /// Finds out who on the network shares their screen.
    pub fn look(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.looking, true) {
            return;
        }
        let system = Arc::clone(&self.system);
        let found = cx.background_spawn(async move { system.machines() });
        cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |this, cx| {
                this.looking = false;
                this.found = Some(found);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn events(&self) -> Events {
        Events {
            attempt: self.attempt,
            sender: self.sender.clone(),
        }
    }

    /// The session on screen.
    pub fn session(&mut self) -> Option<&mut Session> {
        let shown = self.shown?;
        self.tab(shown)
    }

    pub fn tab(&mut self, id: u64) -> Option<&mut Session> {
        self.tabs.iter_mut().find(|session| session.id == id)
    }

    pub fn shown(&self) -> Option<u64> {
        self.shown
    }

    /// Where what the session `id` is asked to do reports to.
    pub fn events_for(&self, id: u64) -> Events {
        Events {
            attempt: id,
            sender: self.sender.clone(),
        }
    }

    pub fn shown_session(&mut self) -> Option<(&mut Session, Events)> {
        let events = self.events_for(self.shown?);
        Some((self.session()?, events))
    }

    fn release_keys(&mut self) {
        if let Some(session) = self.session() {
            session.release_keys();
        }
    }

    /// Lets only the session on screen play its sound and send every picture.
    fn attend(&mut self, cx: &mut Context<Self>) {
        let (shown, sender) = (self.shown, self.sender.clone());
        for session in &mut self.tabs {
            let events = Events {
                attempt: session.id,
                sender: sender.clone(),
            };
            session.set_hidden(shown != Some(session.id), events);
        }
        self.share
            .update(cx, |share, _| share.visible = shown.is_none());
    }

    /// Puts a session on screen: the keys and the pointer are that host's from
    /// now on.
    pub fn show_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab(id).is_none() {
            return;
        }
        if self.shown != Some(id) {
            // What is held was held for the host left behind.
            self.release_keys();
            drop(self.keyboard.poll());
            self.shown = Some(id);
            self.attend(cx);
        }
        window.focus(&self.session_focus, cx);
        cx.notify();
    }

    /// Back to the pages. The sessions carry on in their tabs.
    pub fn show_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.release_keys();
        self.shown = None;
        self.attend(cx);
        // Full screen is for watching a session: the pages have no way out of it.
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        self.page = Page::Computers;
        self.look(cx);
        self.address.update(cx, |state, cx| state.focus(window, cx));
        if let Some((origin, wrong)) = self.ask_later.take() {
            self.ask_password(&origin, wrong, window, cx);
        }
        cx.notify();
    }

    /// Takes back a token filled in for one host once the address is another's.
    pub(crate) fn withdraw_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((host, token)) = &self.prefilled else {
            return;
        };
        // An incomplete edit cannot be dialed. Let undo restore the original
        // address without losing its token.
        let typed = self.address.read(cx).value();
        if typed == host.as_str() || Address::parse(&typed).is_err() {
            return;
        }
        if self.token.read(cx).value() == token.as_str() {
            self.token
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
        self.prefilled = None;
    }

    /// Connects to what the address field says.
    pub fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_using(crate::video::Mode::Gpu265, window, cx);
    }

    pub(crate) fn connect_using(
        &mut self,
        mode: crate::video::Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialing.is_some() || self.shown.is_some() {
            return;
        }
        // Programmatic edits can reach Connect before an input change event.
        self.withdraw_token(window, cx);
        let typed = self.address.read(cx).value();
        let mut address = match Address::parse(&typed) {
            Ok(address) => address,
            Err(error) => {
                self.problem = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let origin = address.origin();
        let token = self.token.read(cx).value().trim().to_owned();
        // A link can remain visible after a failed connection or disconnect.
        // Keep its token in the masked field and bind it to this address.
        if address.token.is_some() {
            self.address
                .update(cx, |state, cx| state.set_value(origin.clone(), window, cx));
        }
        if !token.is_empty() {
            address.token = Some(token);
        }
        if let Some(token) = &address.token {
            self.prefilled = Some((self.address.read(cx).value().to_string(), token.clone()));
            self.token
                .update(cx, |state, cx| state.set_value(token.clone(), window, cx));
        }
        // A second session with a host would end the first: show that one.
        if let Some(open) = self.tabs.iter().find(|session| session.origin == origin) {
            let id = open.id;
            self.problem = None;
            self.show_tab(id, window, cx);
            return;
        }
        if self.asking.as_ref().is_some_and(|asking| *asking != origin) {
            self.stop_asking(window, cx);
        }
        let typed = self
            .asking
            .as_ref()
            .map(|_| self.password.read(cx).value().to_string())
            .filter(|typed| !typed.is_empty());
        let password = typed.or_else(|| self.config.passwords.get(&origin).cloned());
        self.pending_password = password.clone();
        // The token is kept apart, so that the address is safe to show.
        self.pending = Some(Recent {
            address: origin,
            token: address.token.clone(),
        });
        self.attempt += 1;
        self.problem = None;
        self.page = Page::Computers;
        self.dialing = Some(address.host.clone());

        let attempt = self.attempt;
        let system = Arc::clone(&self.system);
        let request = Dial {
            mode,
            address,
            password,
            client_id: self.config.client_id.clone(),
            muted: self.config.muted,
            largest: largest_picture(window, cx),
            events: self.events(),
        };
        let dialed = cx.background_spawn(async move { system.dial(request) });
        cx.spawn_in(window, async move |this, cx| {
            let result = dialed.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.dialed(attempt, result, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn dialed(
        &mut self,
        attempt: u64,
        result: Result<Box<Connected>, Failure>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if attempt != self.attempt {
            if let Ok(stale) = result
                && let Some(call) = stale.call
            {
                hang_up(call);
            }
            return;
        }
        match result {
            Ok(connected) => self.begin(*connected, window, cx),
            Err(failure) => self.failed(failure, window, cx),
        }
        cx.notify();
    }

    fn begin(&mut self, connected: Connected, window: &mut Window, cx: &mut Context<Self>) {
        let mut origin = String::new();
        if let Some(recent) = self.pending.take() {
            origin.clone_from(&recent.address);
            if let Some(password) = self.pending_password.take()
                && connected.host.used_password()
            {
                self.config
                    .passwords
                    .insert(recent.address.clone(), password);
            }
            self.config.remember(recent);
            self.save_config(cx);
        }
        self.stop_asking(window, cx);
        self.dialing = None;
        let id = self.attempt;
        let mut session = Session::new(connected, id, origin);
        // A picture that came while the session was being set up was announced
        // to nobody.
        session.take_picture();
        let name = session.name.clone();
        self.tabs.push(session);
        if self.live.is_none() {
            self.live = Some(session_tasks(window, cx));
        }
        if self.system.raw_keys() {
            self.keyboard.start(window);
        }
        if self.shown.is_none() {
            // Whatever was typed before now, a token perhaps, is not for the
            // host.
            drop(self.keyboard.poll());
            self.show_tab(id, window, cx);
        } else {
            // Not while the keys are another host's.
            self.attend(cx);
            self.tell(Status::Success, format!("Connected to {name}"), cx);
        }
    }

    fn failed(&mut self, failure: Failure, window: &mut Window, cx: &mut Context<Self>) {
        eprintln!("goshview: cannot connect: {}", failure.message);
        self.dialing = None;
        self.pending_password = None;
        let asked_by = failure
            .needs_password
            .then(|| self.pending.as_ref().map(|recent| recent.address.clone()))
            .flatten();
        let Some(origin) = asked_by else {
            self.stop_asking(window, cx);
            if self.shown.is_some() {
                self.tell(
                    Status::Error,
                    format!("Cannot connect: {}", failure.message),
                    cx,
                );
            } else {
                let field = if failure.needs_token {
                    &self.token
                } else {
                    &self.address
                };
                field.update(cx, |state, cx| state.focus(window, cx));
            }
            self.problem = Some(failure.message);
            return;
        };
        // Kept, a wrong one would be sent again and again.
        if failure.wrong_password && self.config.passwords.remove(&origin).is_some() {
            self.save_config(cx);
        }
        self.stop_asking(window, cx);
        self.asking = Some(origin.clone());
        let wrong = failure.wrong_password.then_some(failure.message);
        if self.shown.is_some() {
            // The field is filled in once the keys are no host's.
            let told = format!("{origin} asks for a password: open a new tab to give it");
            self.tell(Status::Warning, told, cx);
            self.ask_later = Some((origin, wrong));
        } else {
            self.ask_password(&origin, wrong, window, cx);
        }
    }

    /// Asks for the password of the host at `origin`.
    fn ask_password(
        &mut self,
        origin: &str,
        wrong: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.weak_entity();
        let cancel = view.clone();
        let field = self.password.clone();
        let host = origin
            .split_once("://")
            .map_or(origin, |(_, rest)| rest)
            .to_owned();
        Modal::new("Password")
            .label(host)
            .size(ModalSize::Small)
            .body(move |_, _| {
                let input = Field::password("Password of this host", &field);
                match &wrong {
                    Some(why) => input.invalid(why.clone()),
                    None => input,
                }
            })
            .confirm("Connect", move |window, cx| {
                let _ = view.update(cx, |this, cx| this.connect(window, cx));
                true
            })
            .on_cancel(move |window, cx| {
                let _ = cancel.update(cx, |this, cx| this.stop_asking(window, cx));
                true
            })
            .open(window, cx);
    }

    /// Forgets what was typed as a password.
    fn stop_asking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.asking = None;
        self.password
            .update(cx, |state, cx| state.set_value("", window, cx));
    }

    fn save_failed(&self, reason: impl std::fmt::Display, cx: &mut Context<Self>) {
        eprintln!("goshview: cannot save settings: {reason}");
        let notice = Notice::new(Status::Error, "Cannot save settings")
            .text("Check that your settings folder is writable and the disk has space.")
            .key("settings-write");
        self.notices.update(cx, |notices, cx| {
            notices.push(notice, cx);
        });
    }

    pub(crate) fn save_config(&self, cx: &mut Context<Self>) {
        if let Some(path) = &self.config_path
            && let Err(error) = self.config.save(path)
        {
            self.save_failed(error, cx);
        }
    }

    /// Whether to ask hosts for their sound, now and from now on.
    pub fn set_muted(&mut self, muted: bool, cx: &mut Context<Self>) {
        self.config.muted = muted;
        self.save_config(cx);
    }

    /// Changes how the window looks, and keeps it.
    pub fn prefer(
        &mut self,
        change: impl FnOnce(&mut Preferences),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        change(&mut self.preferences);
        Carbon::apply(self.preferences.display, cx);
        self.save_preferences(window, cx);
        cx.notify();
    }

    /// The next or the previous of GoshUI's interface scales.
    pub fn zoom(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.preferences.display.scale;
        let next = if up {
            SCALES.iter().copied().find(|scale| *scale > now + 0.01)
        } else {
            SCALES
                .iter()
                .copied()
                .rev()
                .find(|scale| *scale < now - 0.01)
        };
        if let Some(next) = next {
            self.prefer(|preferences| preferences.display.scale = next, window, cx);
        }
    }

    fn save_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preferences.window = Some(WindowPlace::of(window));
        if let Some(saved) = &self.saved {
            let preferences = self.preferences.clone();
            saved.update(cx, |saved, cx| saved.set(preferences, cx));
        }
    }

    /// Gives up connecting.
    pub fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The answer, when it comes, is to an attempt that is over.
        self.attempt += 1;
        self.dialing = None;
        self.address.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    /// Keep decoder failures local to the session that encountered them.
    pub fn retry_video(
        &mut self,
        id: u64,
        mode: crate::video::Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.tab(id) else {
            return;
        };
        let origin = session.origin.clone();
        if origin.is_empty() || self.dialing.is_some() {
            let why = "Video decoding failed. Connect again to retry.";
            self.close_tab(id, Some(why.into()), window, cx);
            return;
        }
        let known = self
            .config
            .recent
            .iter()
            .find(|recent| recent.address == origin);
        let token = known.and_then(|recent| recent.token.clone());
        self.close_tab(id, None, window, cx);
        // A new attempt starts from the pages, not from another tab.
        self.show_pages(window, cx);
        let notice = "Video decoding failed. Reconnecting with the next available decoder.";
        self.tell(Status::Warning, notice, cx);
        self.connect_to_using(origin, token, mode, window, cx);
    }

    pub fn close_tab(
        &mut self,
        id: u64,
        why: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(place) = self.tabs.iter().position(|session| session.id == id) else {
            return;
        };
        let session = self.tabs.remove(place);
        let name = session.name.clone();
        session.close(window);
        if self.tabs.is_empty() {
            self.live = None;
        }
        if self.shown != Some(id) {
            if let Some(why) = why {
                self.tell(Status::Warning, format!("{name}: {why}"), cx);
            }
            cx.notify();
            return;
        }
        self.shown = None;
        // Closed by hand, the tab that takes its place is shown, as tabs do.
        let next = self
            .tabs
            .get(place.min(self.tabs.len().saturating_sub(1)))
            .map(|session| session.id);
        match next {
            Some(next) if why.is_none() => self.show_tab(next, window, cx),
            _ => {
                self.problem = why;
                self.show_pages(window, cx);
            }
        }
    }

    pub fn show(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub fn say(&mut self, title: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.tell(Status::Success, title, cx);
    }

    pub(crate) fn tell(
        &mut self,
        status: Status,
        title: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let notice = Notice::new(status, title);
        self.notices.update(cx, |notices, cx| {
            notices.push(notice, cx);
        });
    }

    /// The open sessions, to go from one to another.
    pub fn tab_strip(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let ids: Vec<u64> = self.tabs.iter().map(|session| session.id).collect();
        let closing = ids.clone();
        // On the pages none is chosen.
        let chosen = ids
            .iter()
            .position(|id| Some(*id) == self.shown)
            .unwrap_or(ids.len());
        self.tabs
            .iter()
            .fold(
                Tabs::new("sessions")
                    .label("Open sessions")
                    .kind(TabKind::Document),
                |tabs, session| tabs.tab(session.name.clone()).icon(CarbonIcon::Screen),
            )
            .selected(chosen)
            .on_select(
                cx.processor(move |this: &mut Self, place: usize, window, cx| {
                    if let Some(id) = ids.get(place) {
                        this.show_tab(*id, window, cx);
                    }
                }),
            )
            .on_close(
                cx.processor(move |this: &mut Self, place: usize, window, cx| {
                    if let Some(id) = closing.get(place) {
                        this.close_tab(*id, None, window, cx);
                    }
                }),
            )
            .into_any_element()
    }

    fn about(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        AboutDialog::new(NAME)
            .icon(CarbonIcon::Screen)
            .version(env!("CARGO_PKG_VERSION"))
            .link("Source code", SOURCE)
            .open(window, cx);
    }

    /// The frame with the navigation, around the page that is chosen.
    fn frame(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let navigation = Page::ALL
            .iter()
            .fold(
                SideNav::new("places"),
                |navigation, (_, id, label, icon)| navigation.item(*id, *label).icon(*icon),
            )
            .selected(self.page.id())
            .on_select(cx.listener(|this, id: &SharedString, window, cx| {
                if let Some(page) = Page::from_id(id) {
                    this.show(page, window, cx);
                }
            }));
        let page = match self.page {
            Page::Computers => self.computers_page(window, cx).into_any_element(),
            Page::Sharing => self.share.clone().into_any_element(),
            Page::Settings => self.settings_page(window, cx).into_any_element(),
        };
        // Keep the sharing indicator readable even at the largest zoom.
        let compact = window.viewport_size().width < scaled_px(360., cx);
        let status = StatusBar::new().child(self.share.read(cx).summary(compact));
        let status = if compact {
            status
        } else {
            status.end(concat!("goshview ", env!("CARGO_PKG_VERSION")))
        };
        let tabs = (!self.tabs.is_empty()).then(|| self.tab_strip(cx));
        let page = div()
            .size_full()
            .flex()
            .flex_col()
            .children(tabs)
            .child(div().flex_1().min_h_0().child(page));
        AppShell::new(&self.shell, NAME)
            .title_bar()
            .navigation(navigation)
            .end(
                IconButton::new("commands", CarbonIcon::Search, "All commands").on_click(
                    cx.listener(|this, _, window, cx| {
                        Commands::open_palette(&this.commands, window, cx);
                    }),
                ),
            )
            .end(
                IconButton::new("about", CarbonIcon::Information, "About goshview")
                    .on_click(cx.listener(|this, _, window, cx| this.about(window, cx))),
            )
            .status(status)
            .child(page)
    }
}

/// Every command, with its shortcut: the palette lists them.
fn commands(cx: &mut Context<Goshview>) -> Entity<Commands> {
    let view = cx.weak_entity();
    let act = |run: fn(&mut Goshview, &mut Window, &mut Context<Goshview>)| {
        let view = view.clone();
        move |window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |this, cx| run(this, window, cx));
        }
    };
    let list = [
        Command::new("Go", "Computers", ShowComputers)
            .icon(CarbonIcon::Screen)
            .keys("secondary-1")
            .run(act(|this, window, cx| {
                this.show(Page::Computers, window, cx)
            })),
        Command::new("Go", "Share this computer", ShowSharing)
            .icon(CarbonIcon::Network3)
            .keys("secondary-2")
            .run(act(|this, window, cx| this.show(Page::Sharing, window, cx))),
        Command::new("Go", "Settings", ShowSettings)
            .icon(CarbonIcon::Settings)
            .keys("secondary-,")
            .run(act(|this, window, cx| {
                this.show(Page::Settings, window, cx)
            })),
        Command::new("Computers", "Look for computers again", Refresh)
            .icon(CarbonIcon::Renew)
            .keys("secondary-r")
            .run(act(|this, _, cx| this.look(cx))),
        Command::new("View", "Larger", ZoomIn)
            .keys("secondary-=")
            .run(act(|this, window, cx| this.zoom(true, window, cx))),
        Command::new("View", "Smaller", ZoomOut)
            .keys("secondary--")
            .run(act(|this, window, cx| this.zoom(false, window, cx))),
        Command::new("View", "Usual size", ZoomReset)
            .keys("secondary-0")
            .run(act(|this, window, cx| {
                this.prefer(|preferences| preferences.display.scale = 1., window, cx);
            })),
        Command::new("Help", "All commands", ShowCommands)
            .keys("secondary-k")
            .run({
                let view = view.clone();
                move |window: &mut Window, cx: &mut App| {
                    if let Some(view) = view.upgrade() {
                        let commands = view.read(cx).commands.clone();
                        Commands::open_palette(&commands, window, cx);
                    }
                }
            }),
        Command::new("Help", "About goshview", ShowAbout)
            .run(act(|this, window, cx| this.about(window, cx))),
        Command::new("Help", "Quit", Quit)
            .keys("secondary-q")
            .run(|_, cx: &mut App| cx.quit()),
    ];
    cx.new(|cx| {
        let mut commands = Commands::new();
        for command in list {
            commands.add(command, cx);
        }
        commands
    })
}

impl Render for Goshview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for session in &mut self.tabs {
            session.drop_old_pictures(window);
        }
        let content = match self.shown {
            Some(_) => self.session_view(window, cx).into_any_element(),
            None => self.frame(window, cx).into_any_element(),
        };
        let carbon = cx.carbon();
        let body = div()
            .id("goshview")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .bg(carbon.background)
            .text_color(carbon.text_primary)
            .type_style(type_style::BODY_COMPACT_01)
            .child(content)
            .child(ToastLayer::new(&self.notices));
        Commands::scope(&self.commands, body, cx)
    }
}

/// The largest picture worth asking a host for: one that fills the screen the
/// window is on, as the web viewer asks. A larger one costs both computers
/// work and time, only to be scaled down here.
fn largest_picture(window: &Window, cx: &App) -> Option<(u32, u32)> {
    let scale = window.scale_factor();
    let screens: Vec<(Size<Pixels>, f32)> = match window.display(cx) {
        Some(display) => vec![(display.bounds().size, scale)],
        // Not on a screen yet, so any may be the one. Wayland gives their sizes
        // divided by a whole number no smaller than the window's scale.
        None => cx
            .displays()
            .iter()
            .map(|display| (display.bounds().size, scale.ceil()))
            .collect(),
    };
    let even = |length: Pixels, scale: f32| ((f32::from(length) * scale).round() as u32) & !1;
    let (width, height) = screens
        .into_iter()
        .chain([(window.viewport_size(), scale)])
        .fold((0, 0), |(width, height), (size, scale)| {
            (
                width.max(even(size.width, scale)),
                height.max(even(size.height, scale)),
            )
        });
    (width >= 320 && height >= 320).then_some((width, height))
}

/// Whether `keystroke` is one of the window's own chords in a session, which
/// hold Ctrl, Alt and Shift so as to leave the host every ordinary shortcut.
pub fn chord(keystroke: &Keystroke, key: &str) -> bool {
    let held = keystroke.modifiers;
    held.control && held.alt && held.shift && keystroke.key.eq_ignore_ascii_case(key)
}
