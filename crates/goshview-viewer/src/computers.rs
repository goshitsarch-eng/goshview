//! The page of computers: those found on the network, those asleep, an address
//! typed by hand and those used before.

use std::time::{SystemTime, UNIX_EPOCH};

use goshui::CarbonIcon;
use goshui::controls::{
    Button, ButtonKind, ContainedList, ControlSize, EmptyState, Field, IconButton, InlineLoading,
    InlineNotification, Status,
};
use goshui::kit::{
    AnyElement, ClipboardItem, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    Role, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _,
};
use goshui::menu::{ContextMenuExt as _, PopupMenuItem};
use goshui::own_controls::readable;
use goshui::scroll::ScrollArea;
use goshui::shell::Section;
use goshui::theme::{CarbonText as _, scaled, scaled_px, type_style};
use goshview_client::discover::Machine;
use goshview_proto::api;

use crate::app::Goshview;
use crate::row::Row;
use crate::share::ago;

/// Windows narrower than this have less room around the page.
const NARROW: f32 = 672.;
/// From this width, pages of settings have two columns.
const COLUMNS: f32 = 1050.;

/// The heading of a page.
pub fn heading(text: &'static str) -> impl IntoElement {
    div()
        .id("heading")
        .role(Role::Heading)
        .aria_level(1)
        .aria_label(text)
        .type_style(type_style::HEADING_04)
        .child(text)
}

/// A page that scrolls, with its parts one under another.
pub fn page(
    id: &'static str,
    window: &Window,
    cx: &goshui::kit::App,
    parts: Vec<AnyElement>,
) -> impl IntoElement {
    let narrow = is_narrow(window, cx);
    // At large text scales even a single column can be wider than the
    // viewport. Keep the whole column reachable, including its end buttons.
    let area = if window.viewport_size().width < scaled_px(360., cx) {
        ScrollArea::both(id).w_full().min_w(scaled(360.))
    } else {
        ScrollArea::vertical(id)
    };
    area.child(
        div()
            .flex()
            .flex_col()
            .w_full()
            .gap(scaled(24.))
            .p(scaled(if narrow { 16. } else { 32. }))
            .children(parts),
    )
}

/// Groups beside one another where there is room for two, and in one column
/// where there is not.
pub fn columns(
    window: &Window,
    cx: &goshui::kit::App,
    left: Vec<AnyElement>,
    right: Vec<AnyElement>,
) -> AnyElement {
    let column = || {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .max_w(scaled(640.))
            .gap(scaled(24.))
    };
    if window.viewport_size().width < scaled_px(COLUMNS, cx) {
        return column()
            .w_full()
            .flex_none()
            .children(left)
            .children(right)
            .into_any_element();
    }
    div()
        .flex()
        .items_start()
        .w_full()
        .gap(scaled(32.))
        .child(column().children(left))
        .child(column().children(right))
        .into_any_element()
}

fn is_narrow(window: &Window, cx: &goshui::kit::App) -> bool {
    window.viewport_size().width < scaled_px(NARROW, cx)
}

fn system_name(os: &str) -> &str {
    match os {
        "linux" => "Linux",
        "windows" => "Windows",
        "darwin" | "macos" => "macOS",
        other => other,
    }
}

impl Goshview {
    pub fn computers_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut parts: Vec<AnyElement> = vec![heading("Computers").into_any_element()];

        // Above the list, so that it is seen wherever the click was.
        if let Some(host) = &self.dialing {
            parts.push(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(scaled(16.))
                    .child(InlineLoading::new(
                        "dialing",
                        format!("Connecting to {host}…"),
                    ))
                    .child(
                        Button::new("cancel", "Cancel")
                            .kind(ButtonKind::Ghost)
                            .size(ControlSize::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel(window, cx);
                            })),
                    )
                    .into_any_element(),
            );
        }
        if let Some(problem) = self.problem.clone() {
            let view = cx.weak_entity();
            parts.push(
                InlineNotification::new("problem", Status::Error, "Cannot connect")
                    .text(problem)
                    .on_close(move |_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.problem = None;
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
        }

        let narrow = is_narrow(window, cx);
        parts.push(
            div()
                .flex()
                .flex_wrap()
                .items_start()
                .w_full()
                .gap(scaled(32.))
                .child(div().flex_1().min_w(scaled(280.)).child(self.network(cx)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_none()
                        .map(|column| {
                            // Alone on its row in a narrow window, it takes it.
                            if narrow {
                                column.w_full()
                            } else {
                                column.w(scaled(320.)).max_w_full()
                            }
                        })
                        .gap(scaled(32.))
                        .child(self.by_address(cx))
                        .children(self.recent(cx)),
                )
                .into_any_element(),
        );
        page("computers", window, cx, parts).into_any_element()
    }

    /// The machines found, one to a row, each connecting when pressed, and
    /// those asleep that can be woken.
    fn network(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let refresh = Button::new("refresh", "Refresh")
            .icon(CarbonIcon::Renew)
            .kind(ButtonKind::Ghost)
            .size(ControlSize::Small)
            .loading(self.looking)
            .on_click(cx.listener(|this, _, _, cx| this.look(cx)));

        let share = self.share.read(cx);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let asleep: Vec<api::Peer> = share
            .peers
            .iter()
            .filter(|peer| !peer.available && peer.can_wake)
            .cloned()
            .collect();

        let mut rows: Vec<AnyElement> = Vec::new();
        match &self.found {
            None => rows
                .push(InlineLoading::new("looking", "Looking for computers…").into_any_element()),
            Some(Err(why)) => rows.push(
                EmptyState::new(
                    CarbonIcon::Network3,
                    why.to_string(),
                    "Computers on your tailnet are listed here. Any host can still be reached \
                     by its address.",
                )
                .into_any_element(),
            ),
            Some(Ok(machines)) if machines.found.is_empty() => {
                let why = match machines.asked {
                    0 => "No other computer is online.".into(),
                    1 => "The one other computer online is not sharing its screen.".into(),
                    n => format!("None of the {n} computers online is sharing its screen."),
                };
                if asleep.is_empty() {
                    rows.push(
                        EmptyState::new(CarbonIcon::Screen, "No computers to view", why)
                            .into_any_element(),
                    );
                } else {
                    rows.push(readable("nothing-found", why).into_any_element());
                }
            }
            Some(Ok(machines)) => {
                for machine in &machines.found {
                    rows.push(self.machine_row(machine, cx));
                }
            }
        }
        for peer in asleep {
            let seen = peer.last_seen.as_deref().and_then(|seen| ago(seen, now));
            let detail = match seen {
                Some(ago) => format!("Offline · last seen {ago}"),
                None => "Offline".to_owned(),
            };
            let id = peer.id.clone();
            rows.push(
                Row::new(
                    SharedString::from(format!("asleep-{}", peer.id)),
                    CarbonIcon::Asleep,
                    peer.name.clone(),
                    detail,
                )
                .end(
                    Button::new("wake", "Wake")
                        .kind(ButtonKind::Tertiary)
                        .size(ControlSize::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = id.clone();
                            this.share.update(cx, |share, cx| share.wake(id, cx));
                        })),
                )
                .into_any_element(),
            );
        }

        Section::new("network", "On your network")
            .action(refresh)
            .child(div().flex().flex_col().w_full().children(rows))
    }

    fn machine_row(&self, machine: &Machine, cx: &mut Context<Self>) -> AnyElement {
        let mut detail = system_name(&machine.os).to_owned();
        if machine.viewing {
            detail.push_str(" · connected");
        }
        if let Some(reach) = self.reach(machine, cx) {
            detail = format!("{detail} · {reach}");
        }
        let view = cx.weak_entity();
        let chosen = machine.address.clone();
        let connect = move |window: &mut Window, cx: &mut goshui::kit::App| {
            let address = chosen.clone();
            let _ = view.update(cx, |this, cx| this.connect_to(address, None, window, cx));
        };
        let link = machine.address.clone();
        let copy = {
            let view = cx.weak_entity();
            move |cx: &mut goshui::kit::App| {
                cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
                let _ = view.update(cx, |this, cx| this.say("Link copied", cx));
            }
        };
        let (pressed, menu_connect) = (connect.clone(), connect);
        let (button_copy, menu_copy) = (copy.clone(), copy);
        let name: SharedString = machine.name.clone().into();
        let row = Row::new(
            SharedString::from(format!("machine-{}", machine.address)),
            CarbonIcon::Screen,
            name.clone(),
            detail,
        )
        .on_press(format!("Connect to {name}"), pressed)
        .end(
            IconButton::new("copy", CarbonIcon::Copy, format!("Copy the link of {name}"))
                .size(ControlSize::Small)
                .on_click(move |_, _, cx| button_copy(cx)),
        );
        div()
            .id(SharedString::from(format!("menu-{}", machine.address)))
            .w_full()
            .child(row)
            .context_menu(move |menu, _, _| {
                let (connect, copy) = (menu_connect.clone(), menu_copy.clone());
                menu.item(
                    PopupMenuItem::new("Connect").on_click(move |_, window, cx| {
                        connect(window, cx);
                    }),
                )
                .item(PopupMenuItem::new("Copy link").on_click(move |_, _, cx| copy(cx)))
            })
            .into_any_element()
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

    /// Fills the fields and connects, unless an attempt is under way.
    pub fn connect_to(
        &mut self,
        address: String,
        token: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect_to_using(address, token, crate::video::Mode::Gpu265, window, cx);
    }

    pub(crate) fn connect_to_using(
        &mut self,
        address: String,
        token: Option<String>,
        mode: crate::video::Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialing.is_some() {
            return;
        }
        self.address
            .update(cx, |state, cx| state.set_value(address, window, cx));
        self.withdraw_token(window, cx);
        // Without one, Tailscale says who we are.
        self.token.update(cx, |state, cx| {
            state.set_value(token.unwrap_or_default(), window, cx);
        });
        self.connect_using(mode, window, cx);
    }

    fn by_address(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Section::new("by-address", "By address").child(
            div()
                .flex()
                .flex_col()
                .items_start()
                .w_full()
                .gap(scaled(16.))
                .pt(scaled(16.))
                .child(
                    div().w_full().child(
                        Field::text("Address", &self.address)
                            .helper("What the host prints when it starts"),
                    ),
                )
                .child(div().w_full().child(Field::text("Token", &self.token)))
                .child(
                    Button::new("connect", "Connect")
                        .disabled(self.dialing.is_some())
                        .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                ),
        )
    }

    fn recent(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.config.recent.is_empty() {
            return None;
        }
        let view = cx.weak_entity();
        let mut list = ContainedList::new("recent", "Recent");
        for recent in &self.config.recent {
            list = list.item(recent.address.clone()).icon(CarbonIcon::Time);
        }
        let list = list.on_select(move |index, window, cx| {
            let _ = view.update(cx, |this, cx| {
                if let Some(recent) = this.config.recent.get(index).cloned() {
                    this.connect_to(recent.address, recent.token, window, cx);
                }
            });
        });
        Some(div().w_full().when(true, |this| this.child(list)))
    }
}
