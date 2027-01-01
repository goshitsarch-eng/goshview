//! Sharing this computer: what TailRemote's window shows of its host, for the
//! goshview host.

use std::sync::Arc;
use std::time::Duration;

use goshui::controls::{
    Button, ButtonKind, CodeSnippet, ContentSwitcher, ControlSize, Field, InlineLoading,
    InlineNotification, Modal, ModalSize, Status, Toggle,
};
use goshui::desktop::{Notice, NotificationCenter};
use goshui::kit::component::Icon;
use goshui::kit::component::input::{InputEvent, InputState};
use goshui::kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, ImageSource, IntoElement,
    ParentElement as _, Render, RenderImage, SharedString, Styled as _, StyledImage as _,
    Subscription, Window, div, img, prelude::FluentBuilder as _,
};
use goshui::own_controls::readable;
use goshui::shell::Section;
use goshui::theme::scaled;
use goshui::{ActiveCarbon as _, CarbonIcon};
use goshview_proto::api;
use goshview_server::local::Trouble;

use crate::computers::{columns, heading, page};
use crate::system::{LOGS, Snapshot, System};

const EVERY: Duration = Duration::from_secs(3);
/// How often the other computers are asked about, in looks at this one.
const AROUND_EVERY: u32 = 10;
/// The side of the QR code on the page, at 100%.
const QR_SIDE: f32 = 168.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Tailscale,
    Direct,
}

/// What an action has to say for itself when it worked.
type Outcome = Result<Option<String>, String>;

pub struct Share {
    system: Arc<dyn System>,
    notices: Entity<NotificationCenter>,
    pub seen: Option<Snapshot>,
    /// The other hosts: those that answer, then those asleep.
    pub peers: Vec<api::Peer>,
    looking_around: bool,
    /// Whether anyone is looking: nothing is asked otherwise.
    pub visible: bool,
    looking: bool,
    busy: bool,
    pub tab: Tab,
    /// Why the last thing asked for did not work.
    pub problem: Option<String>,
    port: Entity<InputState>,
    editing_port: bool,
    invalid_port: bool,
    password: Entity<InputState>,
    again: Entity<InputState>,
    password_wrong: Option<&'static str>,
    /// Which of the local addresses is shown.
    address: usize,
    /// The code on show and what it says.
    code: Option<(String, Arc<RenderImage>)>,
    old_codes: Vec<Arc<RenderImage>>,
    _subscriptions: Vec<Subscription>,
}

/// How long ago Tailscale's `LastSeen` was.
pub fn ago(last_seen: &str, now: u64) -> Option<String> {
    let seconds = now.saturating_sub(epoch(last_seen)?);
    Some(match seconds {
        ..60 => "just now".to_owned(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    })
}

/// Seconds since 1970 of a time such as `2026-01-02T03:04:05.5+01:00`.
fn epoch(text: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let time = number(11..13)? * 3600 + number(14..16)? * 60 + number(17..19)?;
    // After the fraction of a second comes the offset from UTC.
    let rest = text.get(19..)?;
    let zone = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.as_bytes().first()? {
        b'Z' => 0,
        sign @ (b'+' | b'-') => {
            let hours = zone.get(1..3)?.parse::<i64>().ok()?;
            let minutes = zone.get(4..6)?.parse::<i64>().ok()?;
            let east = hours * 3600 + minutes * 60;
            if *sign == b'+' { east } else { -east }
        }
        _ => return None,
    };
    // Days since 1970, counting years from March so that leap days come last.
    let year = if month <= 2 { year - 1 } else { year };
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = year.div_euclid(400) * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year
        - 719_468;
    u64::try_from(days * 86400 + time - offset).ok()
}

/// A QR code, black on white with the margin scanners want, in every theme.
fn qr_image(data: &str) -> Option<Arc<RenderImage>> {
    const MODULE: u32 = 6;
    const MARGIN: u32 = 4;
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let width = u32::try_from(code.width()).ok()?;
    let colors = code.to_colors();
    let side = (width + 2 * MARGIN) * MODULE;
    let buffer = image::RgbaImage::from_fn(side, side, |x, y| {
        let inside = |at: u32| (at / MODULE).checked_sub(MARGIN).filter(|m| *m < width);
        let dark = inside(x)
            .zip(inside(y))
            .is_some_and(|(x, y)| colors[(y * width + x) as usize] == qrcode::Color::Dark);
        image::Rgba(if dark {
            [0, 0, 0, 255]
        } else {
            [255, 255, 255, 255]
        })
    });
    Some(Arc::new(RenderImage::new(smallvec::smallvec![
        image::Frame::new(buffer)
    ])))
}

fn column() -> goshui::kit::Div {
    div()
        .flex()
        .flex_col()
        .items_start()
        .w_full()
        .gap(scaled(16.))
}

fn line() -> goshui::kit::Div {
    div().flex().flex_wrap().items_center().gap(scaled(8.))
}

fn group(id: &'static str, title: &'static str, content: impl IntoElement) -> AnyElement {
    div()
        .w_full()
        .child(Section::new(id, title).child(div().w_full().pt(scaled(16.)).child(content)))
        .into_any_element()
}

impl Share {
    pub fn new(
        system: Arc<dyn System>,
        notices: Entity<NotificationCenter>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let port = cx.new(|cx| InputState::new(window, cx));
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let again = cx.new(|cx| InputState::new(window, cx).masked(true));
        let subscriptions = vec![cx.subscribe_in(&port, window, |this, _, event, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.save_port(cx);
            }
        })];
        cx.spawn(async move |this, cx| {
            let mut looks = 0u32;
            loop {
                let alive = this.update(cx, |this, cx| {
                    if this.visible {
                        this.look(cx);
                        if looks.is_multiple_of(AROUND_EVERY) {
                            this.look_around(cx);
                        }
                        looks = looks.wrapping_add(1);
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(EVERY).await;
            }
        })
        .detach();
        Self {
            system,
            notices,
            seen: None,
            peers: Vec::new(),
            looking_around: false,
            visible: true,
            looking: false,
            busy: false,
            tab: Tab::Tailscale,
            problem: None,
            port,
            editing_port: false,
            invalid_port: false,
            password,
            again,
            password_wrong: None,
            address: 0,
            code: None,
            old_codes: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    /// One line about this computer's host, for the status bar.
    pub fn summary(&self, compact: bool) -> SharedString {
        let Some(seen) = &self.seen else {
            return "Looking…".into();
        };
        match &seen.host {
            Ok(status) if compact && !status.sessions.is_empty() => "Being viewed".into(),
            Ok(_) if compact => "Sharing".into(),
            Err(Trouble::DirectMode) if compact => "Direct mode".into(),
            Err(Trouble::OtherHost(_)) if compact => "Port in use".into(),
            Err(Trouble::Failed(_)) if compact => "Host error".into(),
            Ok(status) if status.sessions.is_empty() => {
                format!("Sharing as {}", status.name).into()
            }
            Ok(status) => format!("Sharing as {}, being viewed", status.name).into(),
            Err(Trouble::NotRunning) => "Not sharing".into(),
            Err(Trouble::DirectMode) => "Sharing in direct mode".into(),
            Err(Trouble::OtherHost(_)) => "Not sharing: another host has the port".into(),
            Err(Trouble::Failed(_)) => "The host cannot be asked".into(),
        }
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        if self.busy || std::mem::replace(&mut self.looking, true) {
            return;
        }
        let system = Arc::clone(&self.system);
        let seen = cx.background_spawn(async move { system.snapshot() });
        cx.spawn(async move |this, cx| {
            let seen = seen.await;
            let _ = this.update(cx, |this, cx| {
                this.looking = false;
                this.seen = Some(seen);
                cx.notify();
            });
        })
        .detach();
    }

    fn look_around(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.looking_around, true) {
            return;
        }
        let system = Arc::clone(&self.system);
        let peers = cx.background_spawn(async move { system.around() });
        cx.spawn(async move |this, cx| {
            let peers = peers.await;
            let _ = this.update(cx, |this, cx| {
                this.looking_around = false;
                this.peers = peers;
                cx.notify();
            });
        })
        .detach();
    }

    fn say(&mut self, status: Status, title: String, cx: &mut Context<Self>) {
        self.notices.update(cx, |notices, cx| {
            notices.push(Notice::new(status, title), cx);
        });
    }

    /// Does `work` off the interface's thread, then looks again. A failure is
    /// kept on the page.
    fn act(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(&dyn System) -> Outcome + Send + 'static,
    ) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        self.problem = None;
        let system = Arc::clone(&self.system);
        let done = cx.background_spawn(async move {
            let done = work(system.as_ref());
            (done, system.snapshot())
        });
        cx.spawn(async move |this, cx| {
            let (done, seen) = done.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.seen = Some(seen);
                match done {
                    Ok(Some(said)) => this.say(Status::Success, said, cx),
                    Ok(None) => {}
                    Err(why) => this.problem = Some(why),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Wakes a sleeping computer that our host has seen before. It is asked for
    /// from another page, so both outcomes are told in passing.
    pub fn wake(&mut self, id: String, cx: &mut Context<Self>) {
        let system = Arc::clone(&self.system);
        let sent = cx.background_spawn(async move { system.wake(&id) });
        cx.spawn(async move |this, cx| {
            let sent = sent.await;
            let _ = this.update(cx, |this, cx| match sent {
                Ok(via) => this.say(Status::Success, format!("Wake packet sent via {via}."), cx),
                Err(why) => this.say(Status::Error, why, cx),
            });
        })
        .detach();
    }

    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.act(cx, |system| system.start_sharing().map(|()| None));
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.act(cx, |system| system.stop_sharing().map(|()| None));
    }

    fn set_at_login(&mut self, on: bool, cx: &mut Context<Self>) {
        self.act(cx, move |system| system.set_at_login(on).map(|()| None));
    }

    fn set_direct(&mut self, request: api::DirectRequest, cx: &mut Context<Self>) {
        self.act(cx, move |system| {
            system.set_direct(request)?;
            Ok(request
                .rotate_token
                .then(|| "New token made. Those who used the old one are signed out.".to_owned()))
        });
    }

    fn save_port(&mut self, cx: &mut Context<Self>) {
        let typed = self.port.read(cx).value().trim().to_owned();
        // Only the host knows which port its main listener is using.
        let Some(port) = typed
            .parse()
            .ok()
            .and_then(|port| goshview_server::settings::valid_direct_port(port, 0))
        else {
            self.invalid_port = true;
            cx.notify();
            return;
        };
        self.editing_port = false;
        let request = api::DirectRequest {
            port: Some(port),
            ..api::DirectRequest::default()
        };
        self.set_direct(request, cx);
    }

    /// Takes the two fields. `false` keeps the dialog open.
    fn save_password(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let password = self.password.read(cx).value().to_string();
        let again = self.again.read(cx).value().to_string();
        self.password_wrong = if password.is_empty() {
            Some("Type a password.")
        } else if password != again {
            Some("The two differ.")
        } else {
            None
        };
        cx.notify();
        if self.password_wrong.is_some() {
            return false;
        }
        self.forget_typed(window, cx);
        self.act(cx, move |system| {
            system.set_password(&password)?;
            Ok(Some(
                "Password set. Anyone connected is dropped.".to_owned(),
            ))
        });
        true
    }

    fn forget_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password_wrong = None;
        for field in [&self.password, &self.again] {
            field.update(cx, |state, cx| state.set_value("", window, cx));
        }
    }

    pub fn ask_new_password(&mut self, change: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.forget_typed(window, cx);
        let view = cx.weak_entity();
        let (save, cancel) = (view.clone(), view.clone());
        let (password, again) = (self.password.clone(), self.again.clone());
        let title = if change {
            "Change the password"
        } else {
            "Set a password"
        };
        Modal::new(title)
            .size(ModalSize::Small)
            .body(move |_, cx| {
                let wrong = view.upgrade().and_then(|view| view.read(cx).password_wrong);
                let second = Field::password("The same again", &again);
                column()
                    .child(
                        div()
                            .w_full()
                            .child(Field::password("New password", &password)),
                    )
                    .child(div().w_full().child(match wrong {
                        Some(why) => second.invalid(why),
                        None => second,
                    }))
            })
            .confirm("Save password", move |window, cx| {
                save.update(cx, |this, cx| this.save_password(window, cx))
                    .unwrap_or(true)
            })
            .on_cancel(move |window, cx| {
                let _ = cancel.update(cx, |this, cx| this.forget_typed(window, cx));
                true
            })
            .open(window, cx);
    }

    fn ask_remove_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.weak_entity();
        Modal::new("Remove the password?")
            .size(ModalSize::Small)
            .text("Viewers will no longer be asked for one.")
            .danger("Remove", move |_, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.act(cx, |system| {
                        system.clear_password()?;
                        Ok(Some(
                            "Viewers are no longer asked for a password.".to_owned(),
                        ))
                    });
                });
                true
            })
            .open(window, cx);
    }

    fn ask_new_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.weak_entity();
        Modal::new("Make a new token?")
            .size(ModalSize::Small)
            .text("Those who use the old one are signed out and need the new link.")
            .danger("New token", move |_, cx| {
                let _ = view.update(cx, |this, cx| {
                    let request = api::DirectRequest {
                        rotate_token: true,
                        ..api::DirectRequest::default()
                    };
                    this.set_direct(request, cx);
                });
                true
            })
            .open(window, cx);
    }

    /// The QR code of `data`, made once.
    fn code(&mut self, data: &str) -> Option<Arc<RenderImage>> {
        if let Some((said, image)) = &self.code
            && said == data
        {
            return Some(image.clone());
        }
        let image = qr_image(data)?;
        if let Some((_, old)) = self.code.replace((data.to_owned(), image.clone())) {
            self.old_codes.push(old);
        }
        Some(image)
    }

    /// A link, a button to copy it, and its QR code.
    fn link(&mut self, url: &str) -> AnyElement {
        column()
            .child(
                div()
                    .w_full()
                    .child(CodeSnippet::new("link", url.to_owned())),
            )
            .children(self.code(url).map(|image| {
                img(ImageSource::Render(image))
                    .w(scaled(QR_SIDE))
                    .h(scaled(QR_SIDE))
                    .flex_none()
                    .object_fit(goshui::kit::ObjectFit::Contain)
            }))
            .into_any_element()
    }

    fn status(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(seen) = &self.seen else {
            return InlineLoading::new("asking", "Looking…").into_any_element();
        };
        let carbon = cx.carbon();
        let told = |icon: CarbonIcon, color, text: String| {
            line()
                .child(Icon::new(icon).size(scaled(16.)).text_color(color))
                .child(readable("status", text))
        };
        let start = || {
            Button::new("start", "Start sharing")
                .icon(CarbonIcon::PlayFilledAlt)
                .on_click(cx.listener(|this, _, _, cx| this.start(cx)))
        };
        let stop = || {
            Button::new("stop", "Stop sharing")
                .kind(ButtonKind::Secondary)
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
        };
        match &seen.host {
            Ok(status) => column()
                .child(told(
                    CarbonIcon::CheckmarkFilled,
                    carbon.support_success,
                    format!("Sharing as {}", status.name),
                ))
                .when(status.displays.is_empty(), |parts| {
                    parts.child(InlineNotification::new(
                        "no-display",
                        Status::Error,
                        "No display to share",
                    ))
                })
                .child(if seen.service {
                    stop().into_any_element()
                } else {
                    readable("terminal", "Started from a terminal; stop it there.")
                        .into_any_element()
                }),
            Err(Trouble::NotRunning) => column()
                .child(told(
                    CarbonIcon::CircleDash,
                    carbon.icon_secondary,
                    "Not sharing".to_owned(),
                ))
                .child(start())
                // A service that runs and does not answer is failing.
                .when(seen.service, |parts| {
                    parts
                        .child(
                            InlineNotification::new(
                                "failing",
                                Status::Error,
                                "The host keeps failing",
                            )
                            .text(format!("See: {LOGS}")),
                        )
                        .child(stop())
                }),
            Err(Trouble::DirectMode) => column().child(told(
                CarbonIcon::CheckmarkFilled,
                carbon.support_success,
                "Sharing in direct mode, started from a terminal, which printed its address."
                    .to_owned(),
            )),
            Err(Trouble::OtherHost(port)) => column().child(
                InlineNotification::new(
                    "other-host",
                    Status::Warning,
                    "Another host has the port",
                )
                .text(format!(
                    "Another host, perhaps TailRemote's, is using port {port}. Stop it to share \
                     with goshview."
                )),
            ),
            Err(Trouble::Failed(why)) => column().child(
                InlineNotification::new("failed", Status::Error, "The host cannot be asked")
                    .text(why.clone()),
            ),
        }
        .into_any_element()
    }

    fn tailscale_tab(&mut self, status: &api::Status, cx: &mut Context<Self>) -> AnyElement {
        if status.network_error.is_empty() && status.url.starts_with("https://") {
            return column()
                .child(readable("where", "Viewers on your tailnet go to"))
                .child(self.link(&status.url))
                .into_any_element();
        }
        let problem = match status.network_error.as_str() {
            "" => "Tailscale has no address for this computer yet.",
            error => error,
        };
        let os = if cfg!(target_os = "windows") {
            "Windows"
        } else if cfg!(target_os = "macos") {
            "macOS"
        } else {
            "Linux"
        };
        let prompt = format!(
            "Help me troubleshoot goshview on {os} (host: {}). Tailscale says: {problem}. \
             Please help get Tailscale working (tailscale up, MagicDNS, HTTPS certificates, \
             tailscale serve).",
            status.name,
        );
        column()
            .child(
                InlineNotification::new("tailscale", Status::Warning, "Tailscale needs attention")
                    .text(problem.to_owned()),
            )
            .child(
                Button::new("ai", "Copy a prompt for an AI assistant")
                    .kind(ButtonKind::Tertiary)
                    .icon(CarbonIcon::Copy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(prompt.clone()));
                        this.say(Status::Success, "Prompt copied.".to_owned(), cx);
                    })),
            )
            .into_any_element()
    }

    fn direct_tab(&mut self, status: &api::Status, cx: &mut Context<Self>) -> AnyElement {
        let direct = status.direct.clone().unwrap_or_default();
        let enabled = direct.enabled;
        let parts = column()
            .child(
                Toggle::new("direct", "Share on the local network or VPN")
                    .on(enabled)
                    .on_change(cx.processor(|this, on: bool, _, cx| {
                        let request = api::DirectRequest {
                            enabled: Some(on),
                            ..api::DirectRequest::default()
                        };
                        this.set_direct(request, cx);
                    })),
            )
            .children(direct.error.clone().map(|error| {
                InlineNotification::new("direct-error", Status::Error, "Direct sharing failed")
                    .text(error)
            }));
        if !enabled {
            return parts
                .child(readable(
                    "what",
                    "Lets viewers without Tailscale connect over this network.",
                ))
                .into_any_element();
        }
        let port = direct.port;
        let port_line = if self.editing_port {
            let field = Field::number("Port", &self.port);
            line()
                .items_end()
                .child(div().w(scaled(160.)).child(if self.invalid_port {
                    field.invalid("Use 1024 to 65535, except 7443 and 17581.")
                } else {
                    field
                }))
                .child(
                    Button::new("save-port", "Save")
                        .on_click(cx.listener(|this, _, _, cx| this.save_port(cx))),
                )
                .child(
                    Button::new("keep-port", "Cancel")
                        .kind(ButtonKind::Ghost)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.editing_port = false;
                            cx.notify();
                        })),
                )
        } else {
            line()
                .child(readable("port", format!("Port {port}")))
                .child(
                    Button::new("change-port", "Change port")
                        .kind(ButtonKind::Ghost)
                        .size(ControlSize::Small)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.editing_port = true;
                            this.invalid_port = false;
                            this.port.update(cx, |state, cx| {
                                state.set_value(port.to_string(), window, cx);
                                state.focus(window, cx);
                            });
                            cx.notify();
                        })),
                )
        };
        let addresses = self
            .seen
            .as_ref()
            .map(|seen| seen.direct_urls.clone())
            .unwrap_or_default();
        let count = addresses.len();
        let url = addresses.get(self.address % count.max(1)).cloned();
        let others = (count > 1).then(|| {
            let shown = self.address % count + 1;
            Button::new("next-address", format!("Address {shown} of {count}"))
                .kind(ButtonKind::Ghost)
                .size(ControlSize::Small)
                .icon(CarbonIcon::Renew)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.address = this.address.wrapping_add(1);
                    cx.notify();
                }))
        });
        let open = direct.open;
        // There is no token to replace while none is asked.
        let rotate = (!open).then(|| {
            Button::new("rotate", "New token")
                .kind(ButtonKind::DangerTertiary)
                .size(ControlSize::Small)
                .on_click(cx.listener(|this, _, window, cx| this.ask_new_token(window, cx)))
        });
        let without_token = Toggle::new("open", "Connect without a token")
            .on(open)
            .on_change(cx.processor(|this, on: bool, _, cx| {
                let request = api::DirectRequest {
                    open: Some(on),
                    ..api::DirectRequest::default()
                };
                this.set_direct(request, cx);
            }));
        let password = matches!(
            self.seen.as_ref().map(|seen| &seen.password),
            Some(Ok(true))
        );
        let exposed = open.then(|| {
            if password {
                InlineNotification::new("open-to-all", Status::Warning, "No token is asked")
                    .text("Anyone on this network who has the password can control this computer.")
            } else {
                InlineNotification::new(
                    "open-to-all",
                    Status::Error,
                    "Anyone on this network can control this computer",
                )
                .text("Nothing is asked of them. Set a password, or turn this off.")
            }
        });
        parts
            // Before the address, so that it is read before the address is used.
            .child(InlineNotification::new(
                "clear-text",
                Status::Warning,
                "Not encrypted: use it only on a network you trust.",
            ))
            .child(without_token)
            .children(exposed)
            .child(port_line)
            .children(url.map(|url| self.link(&url)))
            .child(line().children(others).children(rotate))
            .into_any_element()
    }

    fn access(&self, cx: &mut Context<Self>) -> AnyElement {
        let set = match self.seen.as_ref().map(|seen| &seen.password) {
            None => return InlineLoading::new("password-loading", "Looking…").into_any_element(),
            Some(Err(why)) => {
                return InlineNotification::new(
                    "password-file",
                    Status::Error,
                    "The password file cannot be read",
                )
                .text(why.clone())
                .into_any_element();
            }
            Some(Ok(set)) => *set,
        };
        let (icon, what) = if set {
            (CarbonIcon::Locked, "Password on")
        } else {
            (CarbonIcon::Unlocked, "No password")
        };
        line()
            .gap(scaled(16.))
            .child(
                line()
                    .child(
                        Icon::new(icon)
                            .size(scaled(16.))
                            .text_color(cx.carbon().icon_primary),
                    )
                    .child(readable("password-state", what)),
            )
            .child(
                Button::new("password", if set { "Change" } else { "Set a password" })
                    .kind(ButtonKind::Tertiary)
                    .size(ControlSize::Small)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.ask_new_password(set, window, cx);
                    })),
            )
            .when(set, |line| {
                line.child(
                    Button::new("no-password", "Remove")
                        .kind(ButtonKind::DangerGhost)
                        .size(ControlSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.ask_remove_password(window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    /// The part about how viewers get here, once the host has answered.
    fn reached(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let status = self.seen.as_ref()?.host.as_ref().ok()?.clone();
        let chosen = self.tab;
        let switcher = ContentSwitcher::new("how", "How viewers reach this computer")
            .size(ControlSize::Small)
            .option("Tailscale")
            .option("LAN / VPN")
            .selected(usize::from(chosen == Tab::Direct))
            .on_select(cx.processor(|this, index: usize, _, cx| {
                this.tab = if index == 0 {
                    Tab::Tailscale
                } else {
                    Tab::Direct
                };
                this.editing_port = false;
                cx.notify();
            }));
        let body = match chosen {
            Tab::Tailscale => self.tailscale_tab(&status, cx),
            Tab::Direct => self.direct_tab(&status, cx),
        };
        let viewers = status.sessions.iter().enumerate().map(|(index, session)| {
            let who = session
                .client_name
                .as_deref()
                .or(session.client_ip.as_deref())
                .unwrap_or("someone");
            InlineNotification::new(
                ("viewer", index),
                Status::Info,
                format!("Being viewed by {who}"),
            )
        });
        Some(group(
            "reach",
            "How viewers reach it",
            column()
                .children(viewers)
                .child(div().w(scaled(240.)).max_w_full().child(switcher))
                .child(body),
        ))
    }
}

impl Render for Share {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for old in self.old_codes.drain(..) {
            let _ = window.drop_image(old);
        }
        let mut parts: Vec<AnyElement> = vec![heading("Share this computer").into_any_element()];
        if let Some(problem) = self.problem.clone() {
            let view = cx.weak_entity();
            parts.push(
                InlineNotification::new("problem", Status::Error, "That did not work")
                    .text(problem)
                    .on_close(move |_, cx: &mut App| {
                        let _ = view.update(cx, |this, cx| {
                            this.problem = None;
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
        }
        if self.busy {
            parts.push(InlineLoading::new("working", "Working…").into_any_element());
        }
        let status = self.status(cx);
        let mut left = vec![group("sharing", "Sharing", status)];
        left.extend(self.reached(cx));
        let access = self.access(cx);
        let mut right = vec![group("access", "Password", access)];
        if let Some(on) = self.seen.as_ref().map(|seen| seen.at_login) {
            right.push(group(
                "login",
                "When you log in",
                Toggle::new("at-login", "Start sharing at login")
                    .on(on)
                    .on_change(cx.processor(|this, on, _, cx| this.set_at_login(on, cx))),
            ));
        }
        parts.push(columns(window, cx, left, right));
        div().size_full().child(page("share", window, cx, parts))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read() {
        assert_eq!(epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(epoch("2026-01-02T03:04:05.123456789Z"), Some(1_767_323_045));
        assert_eq!(epoch("2026-01-02T05:04:05+02:00"), Some(1_767_323_045));
        for bad in ["", "yesterday", "2026-01-02T03:04:05"] {
            assert_eq!(epoch(bad), None, "{bad}");
        }
    }

    #[test]
    fn ages_are_worded_as_tailremote_words_them() {
        let seen = "1970-01-01T00:00:00Z";
        for (now, words) in [
            (5, "just now"),
            (119, "1m ago"),
            (7300, "2h ago"),
            (200_000, "2d ago"),
        ] {
            assert_eq!(ago(seen, now).as_deref(), Some(words));
        }
    }
}
