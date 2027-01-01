//! Tests of the window itself: clicks and keys against a stand-in for this
//! computer and the network, so that no host, Tailscale or systemd is asked.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goshui::ActiveCarbon as _;
use goshui::kit::component::Root;
use goshui::kit::component::WindowExt as _;
use goshui::kit::test::{TestQueryExt as _, TestWindowExt as _};
use goshui::kit::{
    AppContext as _, Entity, ExternalPaths, FileDropEvent, Modifiers, Pixels, Role, Size,
    TestAppContext, VisualTestContext, point, px, size,
};
use goshui::platform::Store;
use goshui::theme::CarbonTheme;
use goshview_client::Host;
use goshview_client::discover::{Machine, Machines, Unavailable};
use goshview_proto::api;
use goshview_proto::input::{ClipboardFile, HostMessage, ViewerMessage};
use goshview_rtc::session::ViewerEvent;
use goshview_server::local::Trouble;

use crate::app::{Goshview, Page, Setup};
use crate::config::{Config, Recent};
use crate::connect::{Connected, Dial, Event, Failure};
use crate::files::Transfer;
use crate::preferences::{self, Preferences};
use crate::share::Tab;
use crate::sound::Sound;
use crate::system::{Snapshot, System};
use crate::video::Video;

/// What one attempt to connect asked for.
#[derive(Debug, Clone, PartialEq)]
struct Asked {
    mode: crate::video::Mode,
    origin: String,
    token: Option<String>,
    password: Option<String>,
    largest: Option<(u32, u32)>,
}

#[derive(Default)]
struct Fake {
    machines: Mutex<Option<Machines>>,
    peers: Mutex<Vec<api::Peer>>,
    snapshot: Mutex<Option<Snapshot>>,
    /// The next answers to attempts to connect. None left is a session.
    refusals: Mutex<VecDeque<Failure>>,
    dialed: Mutex<Vec<Asked>>,
    done: Mutex<Vec<String>>,
    keyring: Mutex<std::collections::BTreeMap<String, String>>,
}

impl Fake {
    fn did(&self, what: impl Into<String>) -> Result<(), String> {
        self.done.lock().unwrap().push(what.into());
        Ok(())
    }

    fn done(&self) -> Vec<String> {
        self.done.lock().unwrap().clone()
    }

    fn dialed(&self) -> Vec<Asked> {
        self.dialed.lock().unwrap().clone()
    }
}

impl System for Fake {
    fn login(&self, origin: &str) -> Result<Option<String>, String> {
        Ok(self.keyring.lock().unwrap().get(origin).cloned())
    }

    fn keep_login(&self, origin: &str, password: &str) -> Result<(), String> {
        self.keyring
            .lock()
            .unwrap()
            .insert(origin.into(), password.into());
        Ok(())
    }

    fn forget_login(&self, origin: &str) -> Result<(), String> {
        self.keyring.lock().unwrap().remove(origin);
        Ok(())
    }

    fn machines(&self) -> Result<Machines, Unavailable> {
        self.machines
            .lock()
            .unwrap()
            .clone()
            .ok_or(Unavailable::NotInstalled)
    }

    fn around(&self) -> Vec<api::Peer> {
        self.peers.lock().unwrap().clone()
    }

    fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().unwrap().clone().unwrap_or(Snapshot {
            host: Err(Trouble::NotRunning),
            service: false,
            at_login: false,
            password: Ok(false),
            direct_urls: Vec::new(),
        })
    }

    fn start_sharing(&self) -> Result<(), String> {
        self.did("start")
    }

    fn stop_sharing(&self) -> Result<(), String> {
        self.did("stop")
    }

    fn set_at_login(&self, on: bool) -> Result<(), String> {
        self.did(format!("at login {on}"))
    }

    fn set_direct(&self, request: api::DirectRequest) -> Result<(), String> {
        self.did(format!("direct {request:?}"))
    }

    fn set_password(&self, password: &str) -> Result<(), String> {
        self.did(format!("password {password}"))
    }

    fn clear_password(&self) -> Result<(), String> {
        self.did("clear password")
    }

    fn wake(&self, id: &str) -> Result<String, String> {
        self.did(format!("wake {id}"))?;
        Ok("the test".into())
    }

    fn dial(&self, request: Dial) -> Result<Box<Connected>, Failure> {
        self.dialed.lock().unwrap().push(Asked {
            mode: request.mode,
            origin: request.address.origin(),
            token: request.address.token.clone(),
            password: request.password,
            largest: request.largest,
        });
        if let Some(refusal) = self.refusals.lock().unwrap().pop_front() {
            return Err(refusal);
        }
        let display = |id: &str, name: &str, primary| api::Display {
            id: id.into(),
            name: name.into(),
            primary,
            ..Default::default()
        };
        // Hosts are told apart by name, as their tabs are.
        let name = request.address.host.split('.').next().unwrap_or_default();
        let name = name.to_owned();
        Ok(Box::new(Connected {
            host: Arc::new(Host::new(request.address)),
            call: None,
            video: Video::start(request.mode, |_| {}).expect("a thread"),
            sound: Sound::default(),
            has_audio: false,
            name,
            displays: vec![display("1", "Left", true), display("2", "Right", false)],
            display_id: "1".into(),
        }))
    }

    fn raw_keys(&self) -> bool {
        false
    }
}

/// A folder of a test's own, removed when it ends.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("goshview-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn config(&self) -> PathBuf {
        self.0.join("viewer.json")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open<'a>(
    cx: &'a mut TestAppContext,
    fake: &Arc<Fake>,
    folder: &Folder,
    start: Option<&str>,
) -> (Entity<Goshview>, &'a mut VisualTestContext) {
    cx.update(goshui::init);
    let store = Store::at(&folder.0);
    let setup = Setup {
        system: Arc::clone(fake) as Arc<dyn System>,
        config_path: Some(folder.config()),
        preferences: Preferences::load(Some(&store)),
        store: Some(store),
        start: start.map(str::to_owned),
    };
    let mut view = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let goshview = cx.new(|cx| Goshview::new(setup, window, cx));
        view = Some(goshview.clone());
        Root::new(goshview, window, cx)
    });
    settle(cx);
    (view.expect("made with the window"), cx)
}

/// Lets what an action started finish and be drawn, dialogs that slide in too.
fn settle(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    cx.update(|window, cx| window.render_frame(cx));
}

/// Clicks the control a screen reader calls `label`.
fn click(cx: &mut VisualTestContext, label: &str) {
    let middle = cx.update(|window, _| window.find_by_label(label).bounds().center());
    cx.simulate_click(middle, Modifiers::none());
    settle(cx);
}

fn press(cx: &mut VisualTestContext, key: &str) {
    cx.update(|window, cx| window.press(key, cx));
    settle(cx);
}

/// Types into the field that has the focus.
fn type_in(cx: &mut VisualTestContext, text: &str) {
    cx.update(|window, cx| window.input(text, cx));
    settle(cx);
}

fn dialog_is_open(cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| window.has_active_dialog(cx))
}

/// What the address and the token fields hold.
fn fields(cx: &mut VisualTestContext, view: &Entity<Goshview>) -> (String, String) {
    view.read_with(cx, |view, cx| {
        (
            view.address.read(cx).value().to_string(),
            view.token.read(cx).value().to_string(),
        )
    })
}

fn in_session(cx: &mut VisualTestContext, view: &Entity<Goshview>) -> bool {
    view.read_with(cx, |view, _| view.shown().is_some())
}

fn page(cx: &mut VisualTestContext, view: &Entity<Goshview>) -> Page {
    view.read_with(cx, |view, _| view.page)
}

fn remember(folder: &Folder, address: &str, token: &str) {
    let mut config = Config::load(Some(&folder.config()));
    config.remember(Recent {
        address: address.into(),
        token: Some(token.into()),
    });
    config.save(&folder.config()).unwrap();
}

fn den() -> Machines {
    Machines {
        found: vec![Machine {
            name: "den".into(),
            address: "https://den.example.ts.net".into(),
            os: "linux".into(),
            viewing: false,
        }],
        asked: 1,
    }
}

fn sharing(password: bool) -> Snapshot {
    Snapshot {
        host: Ok(api::Status {
            name: "study".into(),
            url: "https://study.example.ts.net".into(),
            displays: vec![api::Display::default()],
            direct: Some(api::DirectStatus {
                enabled: true,
                port: 7444,
                token: "TOKEN1".into(),
                open: false,
                error: None,
            }),
            ..Default::default()
        }),
        service: true,
        at_login: false,
        password: Ok(password),
        direct_urls: vec!["http://192.0.2.7:7444/t/TOKEN1".into()],
    }
}

#[goshui::kit::test]
fn shortcuts_and_the_navigation_move_between_pages(cx: &mut TestAppContext) {
    let folder = Folder::new("pages");
    let (view, cx) = open(cx, &Arc::default(), &folder, None);
    assert_eq!(page(cx, &view), Page::Computers);
    cx.simulate_keystrokes("secondary-2");
    assert_eq!(page(cx, &view), Page::Sharing);
    cx.simulate_keystrokes("secondary-,");
    assert_eq!(page(cx, &view), Page::Settings);
    cx.simulate_keystrokes("secondary-1");
    assert_eq!(page(cx, &view), Page::Computers);
    settle(cx);
    click(cx, "Settings");
    assert_eq!(page(cx, &view), Page::Settings);
}

// gpui 0.3.0's test platform segfaults quitting any app with a window there.
#[cfg_attr(target_os = "macos", ignore = "quitting crashes the test platform")]
#[goshui::kit::test]
fn a_theme_chosen_is_applied_at_once_and_returns(cx: &mut TestAppContext) {
    let folder = Folder::new("theme");
    let (_, cx) = open(cx, &Arc::default(), &folder, None);
    cx.simulate_keystrokes("secondary-,");
    settle(cx);
    click(cx, "Dark");
    assert_eq!(cx.read(|cx| cx.carbon().theme()), CarbonTheme::G100);
    click(cx, "Gray 90");
    assert_eq!(cx.read(|cx| cx.carbon().theme()), CarbonTheme::G90);
    click(cx, "Light");
    assert_eq!(cx.read(|cx| cx.carbon().theme()), CarbonTheme::G10);
    click(cx, "Dark");
    cx.quit();

    let stored: Preferences = Store::at(&folder.0)
        .load(preferences::NAME)
        .unwrap()
        .expect("nothing was saved");
    assert_eq!(stored.dark(), CarbonTheme::G90);
    assert_eq!(stored.mode(), preferences::Mode::Dark);
}

#[goshui::kit::test]
fn zooming_changes_the_scale(cx: &mut TestAppContext) {
    let folder = Folder::new("zoom");
    let (view, cx) = open(cx, &Arc::default(), &folder, None);
    let scale =
        |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.preferences.display.scale);
    cx.simulate_keystrokes("secondary-=");
    assert_eq!(scale(cx), 1.25);
    cx.simulate_keystrokes("secondary-- secondary--");
    assert_eq!(scale(cx), 0.9);
    cx.simulate_keystrokes("secondary-0");
    assert_eq!(scale(cx), 1.0);
}

#[goshui::kit::test]
fn a_machine_found_connects_when_pressed(cx: &mut TestAppContext) {
    let folder = Folder::new("machine");
    let fake = Arc::new(Fake::default());
    *fake.machines.lock().unwrap() = Some(den());
    fake.refusals.lock().unwrap().push_back(Failure {
        message: "The host did not answer".into(),
        ..Failure::default()
    });
    let (view, cx) = open(cx, &fake, &folder, None);
    click(cx, "Connect to den");
    assert_eq!(fake.dialed()[0].origin, "https://den.example.ts.net:7443");
    // No larger a picture than this screen can show.
    let screen = cx.update(|window, cx| {
        let size = window.display(cx).expect("a screen").bounds().size;
        let pixels = |length| (f32::from(length) * window.scale_factor()) as u32;
        (pixels(size.width), pixels(size.height))
    });
    assert_eq!(fake.dialed()[0].largest, Some(screen));
    view.read_with(cx, |view, _| {
        assert_eq!(view.problem.as_deref(), Some("The host did not answer"));
        assert!(view.tabs.is_empty() && view.dialing.is_none());
    });

    click(cx, "Connect to den");
    assert!(in_session(cx, &view));
    // Remembered for next time.
    let config = Config::load(Some(&folder.config()));
    assert_eq!(config.recent[0].address, "https://den.example.ts.net:7443");
}

#[goshui::kit::test]
fn a_password_is_asked_for_and_a_wrong_saved_one_forgotten(cx: &mut TestAppContext) {
    let folder = Folder::new("password");
    let mut config = Config::load(Some(&folder.config()));
    config
        .passwords
        .insert("http://192.0.2.9:7444".into(), "old".into());
    config.save(&folder.config()).unwrap();
    let fake = Arc::new(Fake::default());
    fake.refusals.lock().unwrap().push_back(Failure {
        message: "Wrong password".into(),
        needs_password: true,
        wrong_password: true,
        ..Failure::default()
    });
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    assert_eq!(fake.dialed()[0].password.as_deref(), Some("old"));
    assert!(dialog_is_open(cx));
    assert!(Config::load(Some(&folder.config())).passwords.is_empty());

    type_in(cx, "hunter2");
    press(cx, "enter");
    assert_eq!(fake.dialed()[1].password.as_deref(), Some("hunter2"));
    assert!(in_session(cx, &view));
}

#[goshui::kit::test]
fn a_password_typed_for_one_host_is_not_sent_to_another(cx: &mut TestAppContext) {
    let folder = Folder::new("other-host");
    let fake = Arc::new(Fake::default());
    fake.refusals.lock().unwrap().push_back(Failure {
        message: "A password is needed".into(),
        needs_password: true,
        ..Failure::default()
    });
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    type_in(cx, "secret");
    press(cx, "escape");
    assert!(!dialog_is_open(cx));
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.connect_to("http://192.0.2.10:7444".into(), None, window, cx);
        });
    });
    settle(cx);
    assert_eq!(fake.dialed()[1].password, None);
}

/// The token field is filled in for the host used last. It went along to any
/// other address that was typed.
#[goshui::kit::test]
fn a_token_is_not_carried_to_another_host(cx: &mut TestAppContext) {
    let folder = Folder::new("token");
    remember(&folder, "http://192.0.2.1:7444", "THEIRS");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, None);
    assert_eq!(fields(cx, &view).1, "THEIRS");

    // The address has the focus at start, and another is typed over it.
    press(cx, "secondary-a");
    type_in(cx, "192.0.2.2");
    assert_eq!(fields(cx, &view), ("192.0.2.2".into(), String::new()));
    press(cx, "enter");
    assert_eq!(fake.dialed()[0].token, None);
}

#[goshui::kit::test]
fn a_link_token_is_masked_and_stays_with_its_host(cx: &mut TestAppContext) {
    let folder = Folder::new("link-token");
    let fake = Arc::new(Fake::default());
    fake.refusals.lock().unwrap().push_back(Failure::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.1:7444/t/ABC123"));
    assert_eq!(fake.dialed()[0].token.as_deref(), Some("ABC123"));
    assert_eq!(
        fields(cx, &view),
        ("http://192.0.2.1:7444".into(), "ABC123".into())
    );
    assert!(view.read_with(cx, |view, cx| {
        view.token.read(cx).context_menu_capabilities().is_masked()
    }));
    press(cx, "end");
    type_in(cx, "z");
    assert!(fields(cx, &view).0.ends_with("7444z"));
    press(cx, "backspace");
    assert_eq!(fields(cx, &view).1, "ABC123");
    connect_to(cx, &view, "http://192.0.2.2:7444");
    assert_eq!(fake.dialed()[1].token, None);
}

#[goshui::kit::test]
fn an_address_on_the_command_line_takes_no_saved_token(cx: &mut TestAppContext) {
    let folder = Folder::new("start");
    remember(&folder, "http://192.0.2.1:7444", "THEIRS");
    let fake = Arc::new(Fake::default());
    let (_, _) = open(cx, &fake, &folder, Some("http://192.0.2.2:7444"));
    assert_eq!(fake.dialed()[0].token, None);
}

#[goshui::kit::test]
fn every_key_of_a_session_is_the_hosts(cx: &mut TestAppContext) {
    let folder = Folder::new("keys");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    assert!(in_session(cx, &view));

    // Elsewhere these move the focus, press a button, turn pages and zoom.
    cx.simulate_keystrokes("tab enter secondary-2 secondary-= escape");
    settle(cx);
    assert!(in_session(cx, &view));
    assert_eq!(page(cx, &view), Page::Computers);
    view.read_with(cx, |view, _| {
        assert_eq!(view.preferences.display.scale, 1.0);
    });
    let sent: Vec<String> = view.update(cx, |view, _| {
        let session = view.session().expect("in a session");
        session
            .held
            .release()
            .into_iter()
            .filter_map(|message| match message {
                ViewerMessage::Key { code, .. } => Some(code),
                _ => None,
            })
            .collect()
    });
    for code in ["Tab", "Enter", "Digit2", "Equal", "Escape"] {
        assert!(sent.iter().any(|c| c == code), "{code} not in {sent:?}");
    }

    cx.simulate_keystrokes("ctrl-alt-shift-q");
    settle(cx);
    assert!(!in_session(cx, &view));
    // Back with the address ready, so that Enter connects again.
    press(cx, "enter");
    assert!(in_session(cx, &view));
    assert_eq!(fake.dialed().len(), 2);
}

#[goshui::kit::test]
fn the_header_leaves_a_session(cx: &mut TestAppContext) {
    let folder = Folder::new("header");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    cx.simulate_accessibility_activation();
    settle(cx);
    click(cx, "Disconnect");
    assert!(!in_session(cx, &view));
}

#[goshui::kit::test]
fn sharing_is_started_and_what_cannot_be_undone_asks_first(cx: &mut TestAppContext) {
    let folder = Folder::new("sharing");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, None);
    cx.simulate_keystrokes("secondary-2");
    settle(cx);
    click(cx, "Start sharing");
    assert_eq!(fake.done(), ["start"]);

    *fake.snapshot.lock().unwrap() = Some(sharing(true));
    cx.executor().advance_clock(Duration::from_secs(4));
    settle(cx);
    click(cx, "Remove");
    assert!(dialog_is_open(cx));
    assert_eq!(fake.done(), ["start"], "removed without asking");
    press(cx, "escape");
    assert!(!dialog_is_open(cx));
    assert_eq!(fake.done(), ["start"]);

    let share = view.read_with(cx, |view, _| view.share.clone());
    share.update(cx, |share, cx| {
        share.tab = Tab::Direct;
        cx.notify();
    });
    settle(cx);
    click(cx, "New token");
    assert!(dialog_is_open(cx));
    assert_eq!(fake.done(), ["start"], "a new token without asking");
}

#[goshui::kit::test]
fn two_passwords_that_differ_are_not_set(cx: &mut TestAppContext) {
    let folder = Folder::new("set-password");
    let fake = Arc::new(Fake::default());
    let (_, cx) = open(cx, &fake, &folder, None);
    cx.simulate_keystrokes("secondary-2");
    settle(cx);
    click(cx, "Set a password");
    type_in(cx, "one");
    // Past the first field's button that shows what was typed.
    press(cx, "tab");
    press(cx, "tab");
    type_in(cx, "two");
    press(cx, "enter");
    assert!(dialog_is_open(cx));
    assert!(fake.done().is_empty());

    press(cx, "secondary-a");
    type_in(cx, "one");
    press(cx, "enter");
    assert!(!dialog_is_open(cx));
    assert_eq!(fake.done(), ["password one"]);
}

#[goshui::kit::test]
fn a_sleeping_computer_is_woken(cx: &mut TestAppContext) {
    let folder = Folder::new("wake");
    let fake = Arc::new(Fake::default());
    *fake.machines.lock().unwrap() = Some(Machines::default());
    *fake.peers.lock().unwrap() = vec![api::Peer {
        id: "n1".into(),
        name: "loft".into(),
        can_wake: true,
        ..Default::default()
    }];
    let (_, cx) = open(cx, &fake, &folder, None);
    click(cx, "Wake");
    assert_eq!(fake.done(), ["wake n1"]);
}

/// The smallest window the application allows.
fn smallest() -> Size<Pixels> {
    size(px(360.), px(320.))
}

/// Every button that is drawn lies within the window's width, so that none can
/// only be reached by a window that is wider.
fn buttons_fit(cx: &mut VisualTestContext, width: Pixels, place: &str) {
    let buttons = cx.update(|window, _| window.find_all_by_role(Role::Button));
    assert!(!buttons.is_empty(), "no buttons on {place}");
    for button in buttons.iter().filter(|button| button.visible()) {
        assert!(
            button.label().is_some_and(|label| !label.trim().is_empty()),
            "a button on {place} has no name for a screen reader: {:?}",
            button.path()
        );
        let right = button.bounds().bottom_right().x;
        assert!(
            right <= width + px(1.),
            "{:?} on {place} ends at {right:?}, past {width:?}",
            button.label()
        );
    }
}

#[goshui::kit::test]
fn every_page_fits_the_smallest_window(cx: &mut TestAppContext) {
    let folder = Folder::new("small");
    let fake = Arc::new(Fake::default());
    *fake.machines.lock().unwrap() = Some(den());
    *fake.snapshot.lock().unwrap() = Some(sharing(true));
    let (view, cx) = open(cx, &fake, &folder, None);
    // With the tree a screen reader gets, which refuses two elements with one id.
    cx.simulate_accessibility_activation();
    for scale in [1.0, 2.0] {
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.prefer(|p| p.display.scale = scale, window, cx);
            });
        });
        cx.simulate_resize(smallest());
        for (keys, place) in [
            ("secondary-1", "computers"),
            ("secondary-2", "sharing"),
            ("secondary-,", "settings"),
        ] {
            cx.simulate_keystrokes(keys);
            settle(cx);
            buttons_fit(cx, smallest().width, &format!("{place} at {scale}"));
        }
    }
}

#[goshui::kit::test]
fn the_header_of_a_session_fits_any_width(cx: &mut TestAppContext) {
    let folder = Folder::new("small-session");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    cx.simulate_accessibility_activation();
    settle(cx);
    assert!(in_session(cx, &view));
    for width in [360., 439., 440., 639., 640., 1099., 1100., 1280., 1600.] {
        cx.simulate_resize(size(px(width), px(500.)));
        settle(cx);
        buttons_fit(cx, px(width), &format!("a session {width} wide"));
    }
}

/// Hands the session on screen a message as its host would send it.
fn from_host(cx: &mut VisualTestContext, view: &Entity<Goshview>, message: &HostMessage) {
    let payload = message.encode().expect("a message that can be sent");
    cx.update(|window, cx| {
        view.update(cx, |this, cx| {
            let id = this.shown().expect("in a session");
            let event = Event::Rtc(ViewerEvent::Message {
                binary: payload.binary,
                data: payload.data,
            });
            this.session_event(id, event, window, cx);
        });
    });
    settle(cx);
}

fn notice(cx: &mut VisualTestContext, view: &Entity<Goshview>) -> Option<String> {
    view.update(cx, |view, _| {
        let session = view.session().expect("in a session");
        session.notice.as_ref().map(|(notice, _)| notice.clone())
    })
}

#[goshui::kit::test]
fn files_a_host_copies_wait_until_they_are_asked_for(cx: &mut TestAppContext) {
    let folder = Folder::new("offered");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    cx.simulate_accessibility_activation();
    cx.simulate_resize(size(px(1280.), px(500.)));
    settle(cx);
    let offered = |cx: &mut VisualTestContext| {
        view.update(cx, |view, _| {
            view.session().expect("in a session").offered.len()
        })
    };
    let file = |name: &str| ClipboardFile {
        size: 5,
        token: "0".repeat(64),
        name: name.into(),
    };
    from_host(
        cx,
        &view,
        &HostMessage::ClipboardFiles {
            files: vec![file("a.txt")],
        },
    );
    assert_eq!(offered(cx), 1);
    assert_eq!(
        notice(cx, &view).as_deref(),
        Some("The host copied a file: Get clipboard saves them to Downloads")
    );
    let two = vec![file("a.txt"), file("b.txt")];
    from_host(cx, &view, &HostMessage::ClipboardFiles { files: two });
    assert_eq!(offered(cx), 2);
    assert!(
        notice(cx, &view)
            .unwrap()
            .starts_with("The host copied 2 files")
    );
    // Nothing was fetched by itself: the button to send files still says so.
    assert!(cx.update(|window, _| window.try_find_by_label("Send files").is_some()));
    assert!(cx.update(|window, _| window.try_find_by_label("Stop files").is_none()));
    // Once the host copies something else, the files are no longer on offer.
    from_host(
        cx,
        &view,
        &HostMessage::ClipboardText {
            text: "words".into(),
        },
    );
    assert_eq!(offered(cx), 0);
    from_host(
        cx,
        &view,
        &HostMessage::ClipboardFiles {
            files: vec![file("c")],
        },
    );
    from_host(cx, &view, &HostMessage::ClipboardRich);
    assert_eq!(offered(cx), 0);
}

/// While files are on their way the button that sent them stops them, and
/// no others are started.
#[goshui::kit::test]
fn files_on_their_way_can_be_stopped_from_where_they_were_sent(cx: &mut TestAppContext) {
    let folder = Folder::new("sending");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    cx.simulate_accessibility_activation();
    cx.simulate_resize(size(px(1280.), px(500.)));
    settle(cx);
    assert!(cx.update(|window, _| window.try_find_by_label("Send files").is_some()));
    let stopped = |cx: &mut VisualTestContext| {
        view.update(cx, |view, _| {
            let session = view.session().expect("in a session");
            session.transfer.as_ref().map(Transfer::is_stopped)
        })
    };
    view.update(cx, |view, cx| {
        let (session, events) = view.shown_session().expect("in a session");
        session.transfer = Some(Transfer::idle());
        session.send_files(vec![PathBuf::from("/another")], events);
        cx.notify();
    });
    settle(cx);
    assert_eq!(
        notice(cx, &view).as_deref(),
        Some("Files are already on their way: wait, or stop them first")
    );
    assert_eq!(stopped(cx), Some(false));
    assert!(cx.update(|window, _| window.try_find_by_label("Send files").is_none()));
    click(cx, "Stop files");
    assert_eq!(stopped(cx), Some(true));
    // It is over when it says so, which is when its thread has let go.
    assert!(cx.update(|window, _| window.try_find_by_label("Stop files").is_some()));
    cx.update(|window, cx| {
        view.update(cx, |this, cx| {
            let id = this.shown().expect("in a session");
            let ended = Event::Transferred("Stopped.".into());
            this.session_event(id, ended, window, cx);
        });
    });
    settle(cx);
    assert_eq!(stopped(cx), None);
    assert_eq!(notice(cx, &view).as_deref(), Some("Stopped."));
    assert!(cx.update(|window, _| window.try_find_by_label("Send files").is_some()));
}

/// Files dropped on the picture are for the host, like the ones chosen with
/// the button.
#[goshui::kit::test]
fn files_dropped_on_the_picture_are_sent(cx: &mut TestAppContext) {
    let folder = Folder::new("dropped");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    cx.simulate_accessibility_activation();
    cx.simulate_resize(size(px(1280.), px(500.)));
    settle(cx);
    // With others on their way, so that nothing is sent to a host that is not
    // there: the answer shows where the drop went.
    view.update(cx, |view, _| {
        view.session().expect("in a session").transfer = Some(Transfer::idle());
    });
    let position = point(px(640.), px(300.));
    let paths = ExternalPaths(smallvec::smallvec![PathBuf::from("/dropped")]);
    cx.simulate_event(FileDropEvent::Entered { position, paths });
    assert_eq!(notice(cx, &view), None);
    cx.simulate_event(FileDropEvent::Submit { position });
    settle(cx);
    assert_eq!(
        notice(cx, &view).as_deref(),
        Some("Files are already on their way: wait, or stop them first")
    );
}

#[goshui::kit::test]
fn a_narrow_header_keeps_its_other_controls_in_a_menu(cx: &mut TestAppContext) {
    let folder = Folder::new("folded");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    cx.simulate_accessibility_activation();
    cx.simulate_resize(size(px(360.), px(500.)));
    settle(cx);
    assert!(cx.update(|window, _| window.try_find_by_label("Full screen").is_none()));
    click(cx, "More actions");
    // Past the two displays, the password and "Send files" to "Send
    // clipboard", with nothing to send.
    for _ in 0..5 {
        press(cx, "down");
    }
    press(cx, "enter");
    let notice = view.update(cx, |view, _| {
        let session = view.session().expect("in a session");
        session.notice.as_ref().map(|(notice, _)| notice.clone())
    });
    assert_eq!(notice.as_deref(), Some("Your clipboard has no text"));

    // Once the menu is gone the keys are the host's again, and the ones that
    // worked the menu never were.
    let held = |cx: &mut VisualTestContext| {
        view.update(cx, |view, _| {
            view.session().expect("in a session").held.release().len()
        })
    };
    assert_eq!(held(cx), 0);
    cx.simulate_keystrokes("a");
    assert_eq!(held(cx), 1);
}

#[goshui::kit::test]
fn a_menu_open_in_a_session_takes_the_keys(cx: &mut TestAppContext) {
    let folder = Folder::new("menu-keys");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://192.0.2.9:7444"));
    cx.simulate_accessibility_activation();
    cx.simulate_resize(size(px(700.), px(500.)));
    settle(cx);
    click(cx, "Display of the host");
    cx.simulate_keystrokes("down escape");
    settle(cx);
    // Nothing was sent for them, neither pressed nor still held.
    let held = view.update(cx, |view, _| {
        view.session().expect("in a session").held.release().len()
    });
    assert_eq!(held, 0);
    assert!(in_session(cx, &view));
    // Escape closed the menu, so the next key is the host's.
    cx.simulate_keystrokes("a");
    let held = view.update(cx, |view, _| {
        view.session().expect("in a session").held.release().len()
    });
    assert_eq!(held, 1);
}

#[goshui::kit::test]
fn a_machine_is_reached_and_pressed_without_the_mouse(cx: &mut TestAppContext) {
    let folder = Folder::new("keyboard-only");
    let fake = Arc::new(Fake::default());
    *fake.machines.lock().unwrap() = Some(den());
    let (view, cx) = open(cx, &fake, &folder, None);
    cx.simulate_accessibility_activation();
    settle(cx);
    let on_the_machine = |cx: &mut VisualTestContext| {
        cx.update(|window, _| {
            window
                .try_find_by_label("Connect to den")
                .is_some_and(|row| row.focused() == Some(true))
        })
    };
    let mut tabs = 0;
    while !on_the_machine(cx) {
        tabs += 1;
        assert!(tabs < 20, "Tab does not reach the machine");
        press(cx, "tab");
    }
    press(cx, "enter");
    assert!(in_session(cx, &view));
}

/// What the tabs on screen are called, and which the window shows.
fn tabs(cx: &mut VisualTestContext, view: &Entity<Goshview>) -> (Vec<String>, Option<String>) {
    view.read_with(cx, |view, _| {
        let names = view.tabs.iter().map(|session| session.name.clone());
        let shown = view
            .tabs
            .iter()
            .find(|session| Some(session.id) == view.shown());
        (names.collect(), shown.map(|session| session.name.clone()))
    })
}

fn click_tab(cx: &mut VisualTestContext, name: &str) {
    let middle = cx.update(|window, _| {
        window
            .find_all_by_role(Role::Tab)
            .iter()
            .find(|tab| tab.label() == Some(name))
            .unwrap_or_else(|| panic!("no tab {name}"))
            .bounds()
            .center()
    });
    cx.simulate_click(middle, Modifiers::none());
    settle(cx);
}

/// Types an address on the Computers page and presses Enter.
fn connect_to(cx: &mut VisualTestContext, view: &Entity<Goshview>, address: &str) {
    cx.update(|window, cx| {
        view.update(cx, |this, cx| {
            this.address.update(cx, |state, cx| {
                state.set_value(address.to_owned(), window, cx);
                state.focus(window, cx);
            });
        });
    });
    settle(cx);
    press(cx, "enter");
}

/// The keys the session on screen holds down on its host, lifting them.
fn held(cx: &mut VisualTestContext, view: &Entity<Goshview>) -> usize {
    view.update(cx, |view, _| {
        view.session().expect("in a session").held.release().len()
    })
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// A window with a session with `one` and, shown, one with `two`.
fn two_tabs<'a>(
    cx: &'a mut TestAppContext,
    fake: &Arc<Fake>,
    folder: &Folder,
) -> (Entity<Goshview>, &'a mut VisualTestContext) {
    let (view, cx) = open(cx, fake, folder, Some("http://one.example:7444"));
    cx.simulate_accessibility_activation();
    settle(cx);
    click(cx, "New tab");
    assert!(!in_session(cx, &view));
    connect_to(cx, &view, "http://two.example:7444");
    assert_eq!(
        tabs(cx, &view),
        (names(&["one", "two"]), Some("two".into()))
    );
    (view, cx)
}

#[goshui::kit::test]
fn the_keys_go_to_the_tab_on_screen_and_no_other(cx: &mut TestAppContext) {
    let folder = Folder::new("tabs");
    let fake = Arc::new(Fake::default());
    let (view, cx) = two_tabs(cx, &fake, &folder);

    cx.simulate_keystrokes("a");
    cx.simulate_keystrokes("ctrl-alt-shift-p");
    settle(cx);
    assert_eq!(tabs(cx, &view).1, Some("one".into()));
    // What was held on the other host was let go when it left the screen.
    let still = view.update(cx, |view, _| view.tabs[1].held.release().len());
    assert_eq!((held(cx, &view), still), (0, 0));
    cx.simulate_keystrokes("b");
    assert_eq!(held(cx, &view), 1);

    // By the mouse, and the keys come along.
    click_tab(cx, "two");
    assert_eq!(tabs(cx, &view).1, Some("two".into()));
    cx.simulate_keystrokes("c");
    assert_eq!(held(cx, &view), 1);
    cx.simulate_keystrokes("ctrl-alt-shift-n");
    settle(cx);
    assert_eq!(tabs(cx, &view).1, Some("one".into()));

    // To the pages and back, by keys alone.
    cx.simulate_keystrokes("ctrl-alt-shift-t");
    settle(cx);
    assert_eq!(tabs(cx, &view), (names(&["one", "two"]), None));
    cx.simulate_keystrokes("ctrl-alt-shift-n");
    settle(cx);
    assert_eq!(tabs(cx, &view).1, Some("one".into()));
}

#[goshui::kit::test]
fn closing_a_tab_shows_its_neighbour_and_the_last_the_pages(cx: &mut TestAppContext) {
    let folder = Folder::new("closing");
    let fake = Arc::new(Fake::default());
    let (view, cx) = two_tabs(cx, &fake, &folder);
    click(cx, "Disconnect");
    assert_eq!(tabs(cx, &view), (names(&["one"]), Some("one".into())));
    cx.simulate_keystrokes("ctrl-alt-shift-q");
    settle(cx);
    assert_eq!(tabs(cx, &view), (Vec::new(), None));
}

#[goshui::kit::test]
fn a_host_already_open_is_shown_rather_than_dialed_again(cx: &mut TestAppContext) {
    let folder = Folder::new("again");
    let fake = Arc::new(Fake::default());
    let (view, cx) = two_tabs(cx, &fake, &folder);
    cx.simulate_keystrokes("ctrl-alt-shift-t");
    settle(cx);
    connect_to(cx, &view, "http://one.example:7444");
    assert_eq!(
        tabs(cx, &view),
        (names(&["one", "two"]), Some("one".into()))
    );
    assert_eq!(fake.dialed().len(), 2);
}

#[goshui::kit::test]
fn a_hidden_session_that_ends_leaves_the_one_on_screen(cx: &mut TestAppContext) {
    let folder = Folder::new("hidden-ends");
    let fake = Arc::new(Fake::default());
    let (view, cx) = two_tabs(cx, &fake, &folder);
    let hidden = view.read_with(cx, |view, _| view.tabs[0].id);
    cx.update(|window, cx| {
        view.update(cx, |this, cx| {
            let ended = Event::Rtc(ViewerEvent::Disconnected);
            this.session_event(hidden, ended, window, cx);
        });
    });
    settle(cx);
    assert_eq!(tabs(cx, &view), (names(&["two"]), Some("two".into())));
}

#[goshui::kit::test]
fn video_that_cannot_be_decoded_starts_the_session_over(cx: &mut TestAppContext) {
    let folder = Folder::new("not-decoded");
    let fake = Arc::new(Fake::default());
    let (view, cx) = two_tabs(cx, &fake, &folder);
    let shown = view.read_with(cx, |view, _| view.shown().expect("a session"));
    cx.update(|window, cx| {
        view.update(cx, |this, cx| {
            let event = Event::Video(crate::video::VideoEvent::Retry(crate::video::Mode::Gpu264));
            this.session_event(shown, event, window, cx);
        });
    });
    settle(cx);
    // The same host was asked again, and its tab is back on show.
    let dialed = fake.dialed();
    assert_eq!(dialed.len(), 3);
    assert_eq!(dialed[2].origin, dialed[1].origin);
    assert_eq!(dialed[1].mode, crate::video::Mode::Gpu265);
    assert_eq!(dialed[2].mode, crate::video::Mode::Gpu264);
    assert_eq!(
        tabs(cx, &view),
        (names(&["one", "two"]), Some("two".into()))
    );
}

#[goshui::kit::test]
fn a_password_asked_for_behind_a_session_waits_for_the_pages(cx: &mut TestAppContext) {
    let folder = Folder::new("password-behind");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://one.example:7444"));
    cx.simulate_keystrokes("ctrl-alt-shift-t");
    settle(cx);
    fake.refusals.lock().unwrap().push_back(Failure {
        needs_password: true,
        ..Failure::default()
    });
    // Back in the first session before the second host has answered.
    cx.update(|window, cx| {
        view.update(cx, |this, cx| {
            this.address.update(cx, |state, cx| {
                state.set_value("http://two.example:7444", window, cx);
            });
            this.connect(window, cx);
            let first = this.tabs[0].id;
            this.show_tab(first, window, cx);
        });
    });
    settle(cx);
    assert!(!dialog_is_open(cx), "a dialog would take the host's keys");
    cx.simulate_keystrokes("a");
    assert_eq!(held(cx, &view), 1);
    cx.simulate_keystrokes("ctrl-alt-shift-t");
    settle(cx);
    assert!(dialog_is_open(cx));
}

#[goshui::kit::test]
fn no_session_on_screen_means_no_full_screen(cx: &mut TestAppContext) {
    let folder = Folder::new("full-screen");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some("http://one.example:7444"));
    cx.simulate_accessibility_activation();
    settle(cx);
    let full = |cx: &mut VisualTestContext| cx.update(|window, _| window.is_fullscreen());

    // Left with the header's button, which says so.
    click(cx, "Full screen");
    assert!(full(cx));
    click(cx, "Leave full screen");
    assert!(!full(cx));

    // Ended by hand, and ended by the host.
    for by_the_host in [false, true] {
        if by_the_host {
            connect_to(cx, &view, "http://one.example:7444");
        }
        cx.simulate_keystrokes("ctrl-alt-shift-f");
        settle(cx);
        assert!(full(cx));
        if by_the_host {
            let id = view.read_with(cx, |view, _| view.tabs[0].id);
            cx.update(|window, cx| {
                view.update(cx, |this, cx| {
                    let ended = Event::Rtc(ViewerEvent::Disconnected);
                    this.session_event(id, ended, window, cx);
                });
            });
            settle(cx);
        } else {
            click(cx, "Disconnect");
        }
        assert!(!in_session(cx, &view));
        assert!(!full(cx), "stuck in full screen");
    }
}

#[goshui::kit::test]
fn going_without_a_token_is_a_switch_that_says_what_it_does(cx: &mut TestAppContext) {
    let folder = Folder::new("open");
    let fake = Arc::new(Fake::default());
    *fake.snapshot.lock().unwrap() = Some(sharing(false));
    let (view, cx) = open(cx, &fake, &folder, None);
    cx.simulate_accessibility_activation();
    cx.simulate_keystrokes("secondary-2");
    settle(cx);
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.share.update(cx, |share, cx| {
                share.tab = Tab::Direct;
                cx.notify();
            });
            window.refresh();
        });
    });
    settle(cx);
    // What a screen reader is told, messages included.
    let said = |cx: &mut VisualTestContext, words: &str| {
        cx.update(|window, cx| {
            window.refresh();
            window.render_frame(cx);
            window
                .debug_a11y_tree_json()
                .expect("asked for")
                .contains(words)
        })
    };
    const EXPOSED: &str = "Anyone on this network can control this computer";
    assert!(!said(cx, EXPOSED));
    click(cx, "Connect without a token");
    assert!(
        fake.done()
            .iter()
            .any(|what| what.contains("open: Some(true)")),
        "{:?}",
        fake.done()
    );

    // The host says it is open: the window says what that means, and there is
    // no token to replace.
    for password in [false, true] {
        let mut snapshot = sharing(password);
        let status = snapshot.host.as_mut().expect("a host");
        status.direct.as_mut().expect("shared directly").open = true;
        *fake.snapshot.lock().unwrap() = Some(snapshot);
        cx.executor().advance_clock(Duration::from_secs(4));
        settle(cx);
        assert_eq!(said(cx, EXPOSED), !password);
        assert_eq!(said(cx, "No token is asked"), password);
        assert!(cx.update(|window, _| window.try_find_by_label("New token").is_none()));
    }
}

const STUDY: &str = "http://192.0.2.9:7444";

/// The keys sent to the host in the tab at `tab`, as `+KeyA` and `-KeyA`.
fn keys_sent(cx: &mut VisualTestContext, view: &Entity<Goshview>, tab: usize) -> Vec<String> {
    view.read_with(cx, |view, _| {
        view.tabs[tab]
            .sent
            .borrow()
            .iter()
            .filter_map(|message| match message {
                ViewerMessage::Key { down, code, .. } => {
                    Some(format!("{}{code}", if *down { '+' } else { '-' }))
                }
                _ => None,
            })
            .collect()
    })
}

/// A session with a password already saved for its computer.
fn with_login<'a>(
    cx: &'a mut TestAppContext,
    fake: &Arc<Fake>,
    folder: &Folder,
    password: &str,
) -> (Entity<Goshview>, &'a mut VisualTestContext) {
    let mut config = Config::load(Some(&folder.config()));
    config.logins.insert(STUDY.into());
    config.save(&folder.config()).unwrap();
    fake.keep_login(STUDY, password).unwrap();
    open(cx, fake, folder, Some(STUDY))
}

#[goshui::kit::test]
fn a_password_is_saved_in_the_keyring_and_typed_as_keys(cx: &mut TestAppContext) {
    let folder = Folder::new("login");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, Some(STUDY));

    click(cx, "Save password");
    assert!(dialog_is_open(cx));
    type_in(cx, "aB!");
    press(cx, "enter");
    assert!(!dialog_is_open(cx));
    assert_eq!(fake.login(STUDY).unwrap().as_deref(), Some("aB!"));
    // The file says there is one, not what it is.
    let file = std::fs::read_to_string(folder.config()).unwrap();
    assert!(file.contains("logins") && !file.contains("aB!"), "{file}");
    // Nothing typed into the dialog went to the host.
    assert_eq!(keys_sent(cx, &view, 0), [""; 0]);

    click(cx, "Type password");
    assert_eq!(
        keys_sent(cx, &view, 0),
        [
            "+KeyA",
            "-KeyA",
            "+ShiftLeft",
            "+KeyB",
            "-KeyB",
            "-ShiftLeft",
            "+ShiftLeft",
            "+Digit1",
            "-Digit1",
            "-ShiftLeft",
        ]
    );
}

#[goshui::kit::test]
fn the_keyboard_waits_while_a_password_is_typed(cx: &mut TestAppContext) {
    let folder = Folder::new("login-busy");
    let fake = Arc::new(Fake::default());
    let (view, cx) = with_login(cx, &fake, &folder, "abc");

    // The chord types it, and a key struck meanwhile stays out of it.
    cx.simulate_keystrokes("ctrl-alt-shift-k");
    cx.simulate_keystrokes("x");
    settle(cx);
    assert_eq!(
        keys_sent(cx, &view, 0),
        ["+KeyA", "-KeyA", "+KeyB", "-KeyB", "+KeyC", "-KeyC"]
    );
}

#[goshui::kit::test]
fn a_password_is_not_typed_into_another_computer(cx: &mut TestAppContext) {
    let folder = Folder::new("login-tab");
    let fake = Arc::new(Fake::default());
    let one = "http://one.example:7444";
    let mut config = Config::load(Some(&folder.config()));
    config.logins.insert(one.into());
    config.save(&folder.config()).unwrap();
    fake.keep_login(one, "Abcdefgh").unwrap();
    let (view, cx) = two_tabs(cx, &fake, &folder);
    let tabs = view.read_with(cx, |view, _| {
        view.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>()
    });
    let show = |cx: &mut VisualTestContext, tab: usize| {
        cx.update(|window, cx| {
            view.update(cx, |view, cx| view.show_tab(tabs[tab], window, cx));
        });
    };
    show(cx, 0);
    settle(cx);

    // Away with the first key down: the rest goes nowhere.
    cx.update(|window, cx| view.update(cx, |view, cx| view.type_login(window, cx)));
    cx.run_until_parked();
    for _ in 0..3 {
        cx.executor().advance_clock(Duration::from_millis(12));
        cx.run_until_parked();
    }
    show(cx, 1);
    settle(cx);
    assert_eq!(keys_sent(cx, &view, 1), [""; 0]);
    let first = keys_sent(cx, &view, 0);
    let down = first.iter().filter(|key| key.starts_with('+')).count();
    // Some of it was typed, not all, and what had gone down was let go.
    assert!(!first.is_empty() && first.len() < 18, "{first:?}");
    assert_eq!(down * 2, first.len(), "{first:?}");
}

#[goshui::kit::test]
fn a_saved_password_can_be_forgotten(cx: &mut TestAppContext) {
    let folder = Folder::new("login-forget");
    let fake = Arc::new(Fake::default());
    let (_, cx) = with_login(cx, &fake, &folder, "abc");
    cx.simulate_accessibility_activation();
    settle(cx);

    // The first entry of the menu changes it.
    click(cx, "Saved password");
    press(cx, "down");
    press(cx, "enter");
    assert!(dialog_is_open(cx));
    type_in(cx, "xyz");
    press(cx, "enter");
    assert_eq!(fake.login(STUDY).unwrap().as_deref(), Some("xyz"));

    // The second forgets it.
    click(cx, "Saved password");
    press(cx, "down");
    press(cx, "down");
    press(cx, "enter");
    assert_eq!(fake.login(STUDY).unwrap(), None);
    assert!(Config::load(Some(&folder.config())).logins.is_empty());
    click(cx, "Save password");
    assert!(dialog_is_open(cx));
}

#[goshui::kit::test]
fn zoomed_pages_can_scroll_to_the_rightmost_action(cx: &mut TestAppContext) {
    use goshui::kit::{ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};
    let folder = Folder::new("zoomed-pages");
    let fake = Arc::new(Fake::default());
    *fake.machines.lock().unwrap() = Some(den());
    let (view, cx) = open(cx, &fake, &folder, None);
    cx.simulate_resize(size(smallest().width, px(660.)));
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.prefer(|p| p.display.scale = 2., window, cx);
        });
    });
    settle(cx);
    cx.simulate_event(ScrollEvent {
        position: point(px(180.), px(330.)),
        delta: ScrollDelta::Pixels(point(px(-800.), px(0.))),
        modifiers: Modifiers::none(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });
    settle(cx);
    cx.update(|window, _| {
        let copy = window.find_by_label("Copy the link of den");
        assert!(
            copy.visible() && copy.bounds().bottom_right().x <= smallest().width,
            "{:?}",
            copy.bounds()
        );
    });
}

#[goshui::kit::test]
fn invalid_direct_port_keeps_the_editor_open(cx: &mut TestAppContext) {
    let folder = Folder::new("bad-port");
    let fake = Arc::new(Fake::default());
    *fake.snapshot.lock().unwrap() = Some(sharing(false));
    let (view, cx) = open(cx, &fake, &folder, None);
    cx.simulate_keystrokes("secondary-2");
    let share = view.read_with(cx, |view, _| view.share.clone());
    share.update(cx, |share, cx| {
        share.tab = Tab::Direct;
        cx.notify();
    });
    settle(cx);
    click(cx, "Change port");
    for value in ["0", "1023", "7443", "17581", "65536"] {
        cx.simulate_keystrokes("secondary-a");
        type_in(cx, value);
        press(cx, "enter");
        assert!(fake.done().is_empty(), "submitted port {value}");
        assert!(cx.update(|window, _| window.try_find_by_label("Save").is_some()));
    }
    cx.simulate_keystrokes("secondary-a");
    type_in(cx, "65535");
    press(cx, "enter");
    assert!(
        fake.done()
            .iter()
            .any(|action| action.contains("Some(65535)"))
    );
}

#[goshui::kit::test]
fn a_failed_save_warns_in_the_window(cx: &mut TestAppContext) {
    let folder = Folder::new("write-error");
    let fake = Arc::new(Fake::default());
    let (view, cx) = open(cx, &fake, &folder, None);
    // A directory in place of the file makes the final rename fail.
    std::fs::create_dir(folder.config()).unwrap();
    cx.simulate_keystrokes("secondary-,");
    settle(cx);
    for _ in 0..2 {
        click(cx, "Play the sound of computers you view");
        view.read_with(cx, |view, cx| {
            let center = view.notices.read(cx);
            assert_eq!(center.len(), 1);
            let (_, notice) = center.notices().next().unwrap();
            assert_eq!(notice.status(), goshui::controls::Status::Error);
            assert!(notice.title().contains("Cannot save"));
        });
    }
}

#[test]
fn a_failed_save_removes_the_unfinished_settings_file() {
    let folder = Folder::new("unfinished-write");
    std::fs::create_dir(folder.config()).unwrap();
    assert!(Config::default().save(&folder.config()).is_err());
    assert!(folder.config().is_dir());
    assert!(!folder.config().with_extension("new").exists());
}

#[goshui::kit::test]
fn a_narrow_status_bar_keeps_the_viewing_warning(cx: &mut TestAppContext) {
    let folder = Folder::new("compact-status");
    let fake = Arc::new(Fake::default());
    let mut snapshot = sharing(false);
    snapshot
        .host
        .as_mut()
        .unwrap()
        .sessions
        .push(api::SessionSummary::default());
    *fake.snapshot.lock().unwrap() = Some(snapshot);
    let (view, cx) = open(cx, &fake, &folder, None);
    cx.simulate_accessibility_activation();
    cx.simulate_resize(smallest());
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.prefer(|p| p.display.scale = 3., window, cx);
        });
    });
    settle(cx);
    cx.update(|window, cx| {
        window.refresh();
        window.render_frame(cx);
        let tree = window.debug_a11y_tree_json().unwrap();
        assert!(tree.contains("Being viewed"));
        assert!(!tree.contains(concat!("goshview ", env!("CARGO_PKG_VERSION"))));
    });
}

#[goshui::kit::test]
fn troubleshooting_prompt_names_this_platform(cx: &mut TestAppContext) {
    let folder = Folder::new("prompt-os");
    let fake = Arc::new(Fake::default());
    let mut snapshot = sharing(false);
    let host = snapshot.host.as_mut().unwrap();
    host.url.clear();
    host.network_error = "Tailscale is stopped".into();
    *fake.snapshot.lock().unwrap() = Some(snapshot);
    let (_, cx) = open(cx, &fake, &folder, None);
    cx.simulate_keystrokes("secondary-2");
    settle(cx);
    click(cx, "Copy a prompt for an AI assistant");
    let copied = cx
        .update(|_, cx| cx.read_from_clipboard())
        .and_then(|item| item.text())
        .unwrap_or_default();
    let expected = if cfg!(target_os = "windows") {
        "goshview on Windows"
    } else if cfg!(target_os = "macos") {
        "goshview on macOS"
    } else {
        "goshview on Linux"
    };
    assert!(copied.contains(expected), "prompt was: {copied}");
    assert!(!crate::system::LOGS.is_empty());
}
