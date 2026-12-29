//! The window: its frame, the three pages, and what moves between them and a
//! session.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedSender};
use goshui::controls::{Field, IconButton, Modal, ModalSize};
use goshui::desktop::{AboutDialog, Command, Commands, Notice, NotificationCenter, ToastLayer};
use goshui::kit::component::input::{InputEvent, InputState};
use goshui::kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    Keystroke, ParentElement as _, Render, SharedString, Styled as _, Subscription, Window,
    actions, div,
};
use goshui::platform::{Autosave, AutosaveEvent, Store, WindowPlace};
use goshui::shell::{AppShell, ShellState, SideNav, StatusBar, shell_state};
use goshui::theme::{CarbonText as _, SCALES, type_style};
use goshui::{ActiveCarbon as _, Carbon, CarbonIcon};
use goshview_client::Address;
use goshview_client::discover::{Machines, Unavailable};

use crate::config::{Config, Recent};
use crate::connect::{Connected, Dial, Event, Events, Failure, hang_up};
use crate::keyboard::Keyboard;
use crate::preferences::{self, Preferences};
use crate::session::{Session, session_keys};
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

pub enum Screen {
    Choose,
    Dialing(String),
    Session(Box<Session>),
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
    pub screen: Screen,
    pub address: Entity<InputState>,
    pub token: Entity<InputState>,
    pub password: Entity<InputState>,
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
        let token = input("Direct network only", window, cx);
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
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
                if !window.is_window_active()
                    && let Some(session) = this.session()
                {
                    session.release_keys();
                }
            }),
        ];
        if let Some(saved) = &saved {
            subscriptions.push(cx.subscribe(saved, |_, _, event, _| {
                if let AutosaveEvent::Failed(reason) = event {
                    eprintln!("goshview: cannot save settings: {reason}");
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
                    if attempt == this.attempt {
                        this.session_event(event, window, cx);
                        cx.notify();
                    }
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
            let to = match this.screen {
                Screen::Session(_) => &this.session_focus,
                _ => &this.focus,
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
            screen: Screen::Choose,
            address,
            token,
            password,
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
                    if matches!(this.screen, Screen::Choose) && this.page == Page::Computers {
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

    pub fn session(&mut self) -> Option<&mut Session> {
        match &mut self.screen {
            Screen::Session(session) => Some(session),
            _ => None,
        }
    }

    /// Takes back a token filled in for one host once the address is another's.
    fn withdraw_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((host, token)) = &self.prefilled else {
            return;
        };
        if self.address.read(cx).value() == host.as_str() {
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
        if !matches!(self.screen, Screen::Choose) {
            return;
        }
        let typed = self.address.read(cx).value();
        let mut address = match Address::parse(&typed) {
            Ok(address) => address,
            Err(error) => {
                self.problem = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let token = self.token.read(cx).value().trim().to_owned();
        if !token.is_empty() {
            address.token = Some(token);
        }
        // A password typed for one host is not for another.
        let origin = address.origin();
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
        self.screen = Screen::Dialing(address.host.clone());

        let attempt = self.attempt;
        let system = Arc::clone(&self.system);
        let request = Dial {
            address,
            password,
            client_id: self.config.client_id.clone(),
            muted: self.config.muted,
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
        self.stop_asking(window, cx);
        self.share.update(cx, |share, _| share.visible = false);
        let session = Session::new(connected, window, cx);
        self.screen = Screen::Session(Box::new(session));
        if self.system.raw_keys() {
            self.keyboard.start(window);
        }
        // Whatever was typed before now, a token perhaps, is not for the host.
        drop(self.keyboard.poll());
        window.focus(&self.session_focus, cx);
    }

    fn failed(&mut self, failure: Failure, window: &mut Window, cx: &mut Context<Self>) {
        eprintln!("goshview: cannot connect: {}", failure.message);
        self.screen = Screen::Choose;
        self.pending_password = None;
        let asked_by = failure
            .needs_password
            .then(|| self.pending.as_ref().map(|recent| recent.address.clone()))
            .flatten();
        let Some(origin) = asked_by else {
            self.stop_asking(window, cx);
            let field = if failure.needs_token {
                &self.token
            } else {
                &self.address
            };
            field.update(cx, |state, cx| state.focus(window, cx));
            self.problem = Some(failure.message);
            return;
        };
        // Kept, a wrong one would be sent again and again.
        if failure.wrong_password && self.config.passwords.remove(&origin).is_some() {
            self.save_config();
        }
        self.stop_asking(window, cx);
        self.asking = Some(origin.clone());
        let wrong = failure.wrong_password.then_some(failure.message);
        self.ask_password(&origin, wrong, window, cx);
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

    /// Leaves the session or gives up connecting.
    pub fn leave(&mut self, why: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.attempt += 1;
        if let Screen::Session(session) = std::mem::replace(&mut self.screen, Screen::Choose) {
            session.close(window);
        }
        self.page = Page::Computers;
        self.problem = why;
        self.share.update(cx, |share, _| share.visible = true);
        self.look(cx);
        self.address.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    pub fn show(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub fn say(&mut self, title: impl Into<SharedString>, cx: &mut Context<Self>) {
        let notice = Notice::new(goshui::controls::Status::Success, title);
        self.notices.update(cx, |notices, cx| {
            notices.push(notice, cx);
        });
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
        let status = self.share.read(cx).summary();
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
            .status(
                StatusBar::new()
                    .child(status)
                    .end(concat!("goshview ", env!("CARGO_PKG_VERSION"))),
            )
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
        let content = match &mut self.screen {
            Screen::Session(session) => {
                session.drop_old_pictures(window);
                self.session_view(window, cx).into_any_element()
            }
            _ => self.frame(window, cx).into_any_element(),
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

/// Whether `keystroke` is one of the window's own chords in a session, which
/// hold Ctrl, Alt and Shift so as to leave the host every ordinary shortcut.
pub fn chord(keystroke: &Keystroke, key: &str) -> bool {
    let held = keystroke.modifiers;
    held.control && held.alt && held.shift && keystroke.key.eq_ignore_ascii_case(key)
}
