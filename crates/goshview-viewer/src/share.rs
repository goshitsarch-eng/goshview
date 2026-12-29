//! Sharing this computer: what TailRemote's window shows of its host, for the
//! goshview host.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use goshview_proto::api;
use goshview_server::local::{Local, Trouble};
use goshview_server::service::Service;
use goshview_server::settings::default_dir;
use goshview_server::{Settings, direct_urls};
use gpui::{
    AppContext, ClipboardItem, Context, Div, Entity, Focusable, ImageSource, RenderImage,
    SharedString, Window, div, img, prelude::*, px, rgb,
};

use crate::text::{FieldEvent, TextField};
use crate::ui::{button, checkbox};

const EVERY: Duration = Duration::from_secs(3);
/// How often the other computers are asked about, in looks at this one.
const AROUND_EVERY: u32 = 10;
const QR_SIDE: f32 = 168.;
const LOGS: &str = "journalctl --user -u goshview-host";
const QUIET: u32 = 0x9ca3af;
const BAD: u32 = 0xf08080;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Tailscale,
    Direct,
}

/// What was found out about this computer's host.
pub struct Snapshot {
    pub host: Result<api::Status, Trouble>,
    /// The background service is active.
    service: bool,
    at_login: bool,
    password: Result<bool, String>,
    /// Where viewers on the local network would go.
    direct_urls: Vec<String>,
}

fn settings() -> Settings {
    Settings::new(default_dir())
}

fn local() -> Local {
    Local::new(settings())
}

/// Blocks while it asks the host and systemd.
fn gather() -> Snapshot {
    let service = Service::system();
    let host = local().status();
    let direct_urls = host
        .as_ref()
        .ok()
        .and_then(|status| status.direct.as_ref())
        .filter(|direct| direct.enabled)
        .map(|direct| direct_urls(direct.port, &direct.token))
        .unwrap_or_default();
    Snapshot {
        host,
        service: service.is_running(),
        at_login: service.starts_at_login(),
        password: settings()
            .password_hash()
            .map(|hash| hash.is_some())
            .map_err(|error| error.to_string()),
        direct_urls,
    }
}

/// Something to say, and whether it went wrong.
type Note = Option<(String, bool)>;

/// What an action has to say for itself.
type Outcome = Result<Option<String>, String>;

pub struct Share {
    pub seen: Option<Snapshot>,
    /// The other hosts: those that answer, then those asleep.
    pub peers: Vec<api::Peer>,
    looking_around: bool,
    /// Whether anyone is looking: nothing is asked otherwise.
    pub visible: bool,
    looking: bool,
    busy: bool,
    tab: Tab,
    note: Note,
    /// How waking another computer went.
    pub woke: Note,
    port: Entity<TextField>,
    editing_port: bool,
    password: Entity<TextField>,
    again: Entity<TextField>,
    changing_password: bool,
    /// Which of the local addresses is shown.
    address: usize,
    /// The code on show and what it says.
    code: Option<(String, Arc<RenderImage>)>,
    old_codes: Vec<Arc<RenderImage>>,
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

/// A QR code, black on white with the margin scanners want.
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

fn words(text: impl Into<SharedString>, color: u32) -> Div {
    div().text_color(rgb(color)).child(text.into())
}

fn line() -> Div {
    div().flex().flex_wrap().items_center().gap_2()
}

impl Share {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let port = cx.new(|cx| TextField::new("Port", cx));
        let password = cx.new(|cx| TextField::new("New password", cx));
        let again = cx.new(|cx| TextField::new("The same again", cx));
        let (first, second) = (password.focus_handle(cx), again.focus_handle(cx));
        password.update(cx, |field, _| {
            field.secret = true;
            field.next = Some(second);
        });
        again.update(cx, |field, _| {
            field.secret = true;
            field.next = Some(first);
        });
        cx.subscribe(&port, |this, _, _: &FieldEvent, cx| this.save_port(cx))
            .detach();
        for field in [&password, &again] {
            cx.subscribe(field, |this, _, _: &FieldEvent, cx| this.save_password(cx))
                .detach();
        }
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
            seen: None,
            peers: Vec::new(),
            looking_around: false,
            visible: true,
            looking: false,
            busy: false,
            tab: Tab::Tailscale,
            note: None,
            woke: None,
            port,
            editing_port: false,
            password,
            again,
            changing_password: false,
            address: 0,
            code: None,
            old_codes: Vec::new(),
        }
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        if self.busy || std::mem::replace(&mut self.looking, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let seen = cx.background_executor().spawn(async { gather() }).await;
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
        cx.spawn(async move |this, cx| {
            let peers = cx
                .background_executor()
                .spawn(async { goshview_server::look_around(&settings()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.looking_around = false;
                this.peers = peers;
                cx.notify();
            });
        })
        .detach();
    }

    /// Does `work` off the interface's thread, then looks again.
    fn run(
        &mut self,
        cx: &mut Context<Self>,
        say: fn(&mut Self) -> &mut Note,
        work: impl FnOnce() -> Outcome + Send + 'static,
    ) {
        if std::mem::replace(&mut self.busy, true) {
            return;
        }
        *say(self) = None;
        cx.spawn(async move |this, cx| {
            let (done, seen) = cx
                .background_executor()
                .spawn(async move { (work(), gather()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                *say(this) = match done {
                    Ok(said) => said.map(|said| (said, false)),
                    Err(why) => Some((why, true)),
                };
                this.seen = Some(seen);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn act(&mut self, cx: &mut Context<Self>, work: impl FnOnce() -> Outcome + Send + 'static) {
        self.run(cx, |this| &mut this.note, work);
    }

    /// Wakes a sleeping computer that our host has seen before.
    pub fn wake(&mut self, id: String, cx: &mut Context<Self>) {
        self.run(
            cx,
            |this| &mut this.woke,
            move || {
                let sent = local().wake(&id, None).map_err(|why| why.to_string())?;
                Ok(Some(format!("Wake packet sent via {}.", sent.via)))
            },
        );
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.act(cx, || {
            let service = Service::system();
            service.start().map_err(|error| error.to_string())?;
            let local = local();
            for _ in 0..40 {
                thread::sleep(Duration::from_millis(250));
                if local.status().is_ok() {
                    return Ok(None);
                }
            }
            Err(format!("The host did not start. See: {LOGS}"))
        });
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.act(cx, || {
            Service::system()
                .stop()
                .map_err(|error| error.to_string())?;
            thread::sleep(Duration::from_millis(500));
            Ok(None)
        });
    }

    fn set_at_login(&mut self, on: bool, cx: &mut Context<Self>) {
        self.act(cx, move || {
            Service::system()
                .set_starts_at_login(on)
                .map_err(|error| error.to_string())?;
            Ok(None)
        });
    }

    fn set_direct(&mut self, request: api::DirectRequest, cx: &mut Context<Self>) {
        self.act(cx, move || {
            local().set_direct(request).map_err(|why| why.to_string())?;
            Ok(request
                .rotate_token
                .then(|| "New token made. Those who used the old one are signed out.".to_owned()))
        });
    }

    fn save_port(&mut self, cx: &mut Context<Self>) {
        let typed = self.port.read(cx).content.trim().to_owned();
        let Ok(port) = typed.parse::<u16>() else {
            self.note = Some(("That is not a port number.".to_owned(), true));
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

    fn save_password(&mut self, cx: &mut Context<Self>) {
        let password = self.password.read(cx).content.clone();
        let again = self.again.read(cx).content.clone();
        let wrong = if password.is_empty() {
            Some("Type a password.")
        } else if password != again {
            Some("The two differ.")
        } else {
            None
        };
        if let Some(wrong) = wrong {
            self.note = Some((wrong.to_owned(), true));
            cx.notify();
            return;
        }
        self.forget_typed(cx);
        self.act(cx, move || {
            settings()
                .set_password(&password)
                .map_err(|error| error.to_string())?;
            Ok(Some(
                "Password set. Anyone connected is dropped.".to_owned(),
            ))
        });
    }

    fn forget_typed(&mut self, cx: &mut Context<Self>) {
        self.changing_password = false;
        for field in [&self.password, &self.again] {
            field.update(cx, |field, cx| field.set(String::new(), cx));
        }
        cx.notify();
    }

    fn remove_password(&mut self, cx: &mut Context<Self>) {
        self.act(cx, || {
            settings()
                .clear_password()
                .map_err(|error| error.to_string())?;
            Ok(Some(
                "Viewers are no longer asked for a password.".to_owned(),
            ))
        });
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

    /// A link with what to do with it.
    fn link(&mut self, url: &str, cx: &mut Context<Self>) -> Div {
        let copied = url.to_owned();
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_2()
            .child(div().w_full().child(url.to_owned()))
            .child(button("copy-link", "Copy link", true).on_click(cx.listener(
                move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                    this.note = Some(("Link copied.".to_owned(), false));
                    cx.notify();
                },
            )))
            .children(self.code(url).map(|image| {
                img(ImageSource::Render(image))
                    .w(px(QR_SIDE))
                    .h(px(QR_SIDE))
                    .rounded_md()
            }))
    }

    fn status_lines(&self, cx: &mut Context<Self>) -> Div {
        let lines = div().flex().flex_col().gap_2();
        let Some(seen) = &self.seen else {
            return lines.child(words("Looking…", QUIET));
        };
        let start = || {
            button("start", "Start sharing", true)
                .on_click(cx.listener(|this, _, _, cx| this.start(cx)))
        };
        let stop = cx.listener(|this, _, _, cx| this.stop(cx));
        match &seen.host {
            Ok(status) => {
                let how = if seen.service {
                    line().child(button("stop", "Stop sharing", false).on_click(stop))
                } else {
                    line().child(words("Started from a terminal; stop it there.", QUIET))
                };
                lines
                    .child(words(format!("● Sharing as {}", status.name), 0x6ee7a0))
                    .children(
                        (status.displays.is_empty()).then(|| words("No display to share.", BAD)),
                    )
                    .child(how)
            }
            Err(Trouble::NotRunning) => lines
                .child(words("○ Not sharing", QUIET))
                .child(line().child(start()))
                // A service that runs and does not answer is failing.
                .children(seen.service.then(|| {
                    line()
                        .child(words(format!("It keeps failing. See: {LOGS}"), BAD))
                        .child(button("stop", "Stop", false).on_click(stop))
                })),
            Err(Trouble::DirectMode) => lines.child(words(
                "● Sharing in direct mode, started from a terminal, which printed its \
                 address.",
                0x6ee7a0,
            )),
            Err(Trouble::OtherHost(port)) => lines.child(words(
                format!(
                    "Another host, perhaps TailRemote's, is using port {port}. Stop it to \
                     share with goshview."
                ),
                0xf0c674,
            )),
            Err(Trouble::Failed(why)) => lines.child(words(why.clone(), BAD)),
        }
    }

    fn tailscale_tab(&mut self, status: &api::Status, cx: &mut Context<Self>) -> Div {
        let tab = div().flex().flex_col().gap_2();
        if status.network_error.is_empty() && status.url.starts_with("https://") {
            return tab
                .child(words("Viewers on your tailnet go to", QUIET))
                .child(self.link(&status.url, cx));
        }
        let problem = match status.network_error.as_str() {
            "" => "Tailscale has no address for this computer yet.",
            error => error,
        };
        let prompt = format!(
            "Help me troubleshoot goshview on Linux (host: {}). Tailscale says: {problem}. \
             Please help get Tailscale working (tailscale up, MagicDNS, HTTPS certificates, \
             tailscale serve).",
            status.name,
        );
        tab.child(words(problem.to_owned(), 0xf0c674))
            .child(line().child(
                button("ai", "Copy a prompt for an AI assistant", false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(prompt.clone()));
                        this.note = Some(("Prompt copied.".to_owned(), false));
                        cx.notify();
                    },
                )),
            ))
    }

    fn direct_tab(&mut self, status: &api::Status, cx: &mut Context<Self>) -> Div {
        let direct = status.direct.clone().unwrap_or_default();
        let enabled = direct.enabled;
        let tab = div().flex().flex_col().gap_2().child(
            checkbox("direct", "Share on the local network or VPN", enabled).on_click(cx.listener(
                move |this, _, _, cx| {
                    let request = api::DirectRequest {
                        enabled: Some(!enabled),
                        ..api::DirectRequest::default()
                    };
                    this.set_direct(request, cx);
                },
            )),
        );
        let tab = tab.children(direct.error.clone().map(|error| words(error, BAD)));
        if !enabled {
            return tab.child(words(
                "Lets viewers without Tailscale connect, with a token.",
                QUIET,
            ));
        }
        let port = direct.port;
        let port_line = if self.editing_port {
            line()
                .child(div().w(px(110.)).child(self.port.clone()))
                .child(
                    button("save-port", "Save", true)
                        .on_click(cx.listener(|this, _, _, cx| this.save_port(cx))),
                )
                .child(button("keep-port", "Cancel", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.editing_port = false;
                        cx.notify();
                    },
                )))
        } else {
            line().child(format!("Port {port}")).child(
                button("change-port", "Change", false).on_click(cx.listener(
                    move |this, _, window: &mut Window, cx| {
                        this.editing_port = true;
                        this.port
                            .update(cx, |field, cx| field.set(port.to_string(), cx));
                        window.focus(&this.port.focus_handle(cx), cx);
                        cx.notify();
                    },
                )),
            )
        };
        let addresses = self
            .seen
            .as_ref()
            .map(|seen| seen.direct_urls.clone())
            .unwrap_or_default();
        let count = addresses.len();
        let url = addresses.get(self.address % count.max(1)).cloned();
        let tab = tab
            .child(port_line)
            .children(url.map(|url| self.link(&url, cx)));
        let others = (count > 1).then(|| {
            let shown = self.address % count + 1;
            button("next-address", format!("Address {shown} of {count}"), false).on_click(
                cx.listener(|this, _, _, cx| {
                    this.address = this.address.wrapping_add(1);
                    cx.notify();
                }),
            )
        });
        tab.child(
            line()
                .children(others)
                .child(button("rotate", "New token", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        let request = api::DirectRequest {
                            rotate_token: true,
                            ..api::DirectRequest::default()
                        };
                        this.set_direct(request, cx);
                    },
                ))),
        )
        .child(words(
            "Not encrypted: use it only on a network you trust.",
            QUIET,
        ))
    }

    fn password_lines(&self, cx: &mut Context<Self>) -> Div {
        let lines = div().flex().flex_col().gap_2();
        let set = match self.seen.as_ref().map(|seen| &seen.password) {
            None => return lines,
            Some(Err(why)) => {
                return lines.child(words(format!("The password file: {why}"), BAD));
            }
            Some(Ok(set)) => *set,
        };
        if self.changing_password {
            return lines
                .child(self.password.clone())
                .child(self.again.clone())
                .child(
                    line()
                        .child(
                            button("save-password", "Save password", true)
                                .on_click(cx.listener(|this, _, _, cx| this.save_password(cx))),
                        )
                        .child(
                            button("keep-password", "Cancel", false)
                                .on_click(cx.listener(|this, _, _, cx| this.forget_typed(cx))),
                        ),
                );
        }
        let ask = cx.listener(
            |this: &mut Self, _: &gpui::ClickEvent, window: &mut Window, cx| {
                this.changing_password = true;
                window.focus(&this.password.focus_handle(cx), cx);
                cx.notify();
            },
        );
        let what = match set {
            true => "Password on",
            false => "No password",
        };
        lines.child(
            line()
                .child(what)
                .child(button("password", if set { "Change" } else { "Set" }, false).on_click(ask))
                .children(set.then(|| {
                    button("no-password", "Remove", false)
                        .on_click(cx.listener(|this, _, _, cx| this.remove_password(cx)))
                })),
        )
    }
}

impl Render for Share {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for old in self.old_codes.drain(..) {
            let _ = window.drop_image(old);
        }
        let status = self.seen.as_ref().and_then(|seen| seen.host.as_ref().ok());
        let status = status.cloned();
        let tabs = status.map(|status| {
            let chosen = self.tab;
            let tab = |id: &'static str, name: &'static str, which: Tab| {
                button(id, name, chosen == which).on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = which;
                    this.editing_port = false;
                    cx.notify();
                }))
            };
            let switch = line()
                .child(tab("tab-tailscale", "Tailscale", Tab::Tailscale))
                .child(tab("tab-direct", "LAN / VPN", Tab::Direct));
            let body = match chosen {
                Tab::Tailscale => self.tailscale_tab(&status, cx),
                Tab::Direct => self.direct_tab(&status, cx),
            };
            let viewers = status.sessions.iter().map(|session| {
                let who = session
                    .client_name
                    .as_deref()
                    .or(session.client_ip.as_deref())
                    .unwrap_or("someone");
                words(format!("Being viewed by {who}"), 0xf0c674)
            });
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(switch)
                .child(body)
                .children(viewers)
        });
        let at_login = self.seen.as_ref().map(|seen| seen.at_login);
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded_md()
            .bg(rgb(0x22262f))
            .child(div().text_lg().child("Share this computer"))
            .child(self.status_lines(cx))
            .children(tabs)
            .child(self.password_lines(cx))
            .children(at_login.map(|on| {
                checkbox("at-login", "Start sharing at login", on)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_at_login(!on, cx)))
            }))
            .children(self.busy.then(|| words("Working…", QUIET)))
            .children(
                self.note
                    .clone()
                    .map(|(note, bad)| words(note, if bad { BAD } else { QUIET })),
            )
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
