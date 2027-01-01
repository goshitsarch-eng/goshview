//! The page of settings: how the window looks, and what sessions do.

use goshui::CarbonIcon;
use goshui::controls::{Button, ButtonKind, ContentSwitcher, ControlSize, IconButton, Toggle};
use goshui::kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _,
    Window, div,
};
use goshui::own_controls::readable;
use goshui::shell::Section;
use goshui::theme::{CarbonTheme, Density, SCALES, scaled};
use goshui::words::ActiveWords as _;

use crate::app::Goshview;
use crate::computers::{columns, heading, page};
use crate::preferences::Mode;

const MODES: [(Mode, &str); 3] = [
    (Mode::System, "System"),
    (Mode::Light, "Light"),
    (Mode::Dark, "Dark"),
];
const LIGHT: [CarbonTheme; 3] = [CarbonTheme::White, CarbonTheme::G10, CarbonTheme::G50];
const DARK: [CarbonTheme; 3] = [CarbonTheme::G75, CarbonTheme::G90, CarbonTheme::G100];

/// A setting's name above its control.
fn labelled(id: &'static str, label: &'static str, control: impl IntoElement) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_col()
        .items_start()
        .gap(scaled(8.))
        .child(readable("label", label))
        .child(control)
}

fn group(id: &'static str, title: &'static str, parts: Vec<AnyElement>) -> AnyElement {
    div()
        .w_full()
        .child(
            Section::new(id, title).child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .w_full()
                    .gap(scaled(16.))
                    .pt(scaled(16.))
                    .children(parts),
            ),
        )
        .into_any_element()
}

impl Goshview {
    fn themes(
        &self,
        id: &'static str,
        label: &'static str,
        themes: [CarbonTheme; 3],
        chosen: CarbonTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut switcher = ContentSwitcher::new(id, label).size(ControlSize::Small);
        for theme in themes {
            switcher = switcher.option(theme.label());
        }
        let switcher = switcher
            .selected(themes.iter().position(|t| *t == chosen).unwrap_or(0))
            .on_select(cx.processor(move |this, index: usize, window, cx| {
                if let Some(theme) = themes.get(index).copied() {
                    this.prefer(|preferences| preferences.set_theme(theme), window, cx);
                }
            }));
        div().w(scaled(320.)).max_w_full().child(switcher)
    }

    pub fn settings_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let display = self.preferences.display;
        let mode = self.preferences.mode();

        let mut theme = ContentSwitcher::new("mode", "Theme").size(ControlSize::Small);
        for (_, name) in MODES {
            theme = theme.option(name);
        }
        let theme = theme
            .selected(MODES.iter().position(|(m, _)| *m == mode).unwrap_or(0))
            .on_select(cx.processor(|this, index: usize, window, cx| {
                if let Some((mode, _)) = MODES.get(index).copied() {
                    this.prefer(|preferences| preferences.set_mode(mode), window, cx);
                }
            }));
        let appearance = vec![
            labelled(
                "theme",
                "Theme",
                div().w(scaled(320.)).max_w_full().child(theme),
            )
            .into_any_element(),
            labelled(
                "light-theme",
                "Light theme",
                self.themes("light", "Light theme", LIGHT, self.preferences.light(), cx),
            )
            .into_any_element(),
            labelled(
                "dark-theme",
                "Dark theme",
                self.themes("dark", "Dark theme", DARK, self.preferences.dark(), cx),
            )
            .into_any_element(),
            Toggle::new("high-contrast", "High contrast")
                .on(display.high_contrast)
                .on_change(cx.processor(|this, on, window, cx| {
                    this.prefer(|p| p.display.high_contrast = on, window, cx);
                }))
                .into_any_element(),
        ];

        let words = cx.words();
        let mut density = ContentSwitcher::new("density", "Density").size(ControlSize::Small);
        for choice in Density::ALL {
            density = density.option(choice.label(words).clone());
        }
        let density = density
            .selected(
                Density::ALL
                    .iter()
                    .position(|d| *d == display.density)
                    .unwrap_or(0),
            )
            .on_select(cx.processor(|this, index: usize, window, cx| {
                if let Some(choice) = Density::ALL.get(index).copied() {
                    this.prefer(|p| p.display.density = choice, window, cx);
                }
            }));
        let percent = format!("{:.0}%", display.scale * 100.);
        let size = vec![
            labelled(
                "density-setting",
                "Density",
                div().w(scaled(360.)).max_w_full().child(density),
            )
            .into_any_element(),
            labelled(
                "scale",
                "Interface scale",
                div()
                    .flex()
                    .items_center()
                    .gap(scaled(8.))
                    .child(
                        IconButton::new("smaller", CarbonIcon::ZoomOut, "Smaller")
                            .disabled(SCALES.first().is_some_and(|s| display.scale <= *s))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.zoom(false, window, cx)),
                            ),
                    )
                    .child(readable("percent", percent).w(scaled(56.)).text_center())
                    .child(
                        IconButton::new("larger", CarbonIcon::ZoomIn, "Larger")
                            .disabled(SCALES.last().is_some_and(|s| display.scale >= *s))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.zoom(true, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("usual", "Usual size")
                            .kind(ButtonKind::Ghost)
                            .size(ControlSize::Small)
                            .disabled((display.scale - 1.).abs() < 0.01)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.prefer(|p| p.display.scale = 1., window, cx);
                            })),
                    ),
            )
            .into_any_element(),
            Toggle::new("reduce-motion", "Reduce motion")
                .on(display.reduce_motion)
                .on_change(cx.processor(|this, on, window, cx| {
                    this.prefer(|p| p.display.reduce_motion = on, window, cx);
                }))
                .into_any_element(),
        ];

        let sessions = vec![
            Toggle::new("sound", "Play the sound of computers you view")
                .on(!self.config.muted)
                .on_change(cx.processor(|this, on: bool, _, cx| {
                    this.set_muted(!on, cx);
                    cx.notify();
                }))
                .into_any_element(),
            readable(
                "chords",
                "While viewing, every key goes to the other computer. Ctrl+Alt+Shift+Q \
                 disconnects, and Ctrl+Alt+Shift+F switches full screen.",
            )
            .into_any_element(),
        ];

        let groups = columns(
            window,
            cx,
            vec![group("appearance", "Appearance", appearance)],
            vec![
                group("size", "Size and motion", size),
                group("sessions", "Sessions", sessions),
            ],
        );
        page(
            "settings",
            window,
            cx,
            vec![heading("Settings").into_any_element(), groups],
        )
        .into_any_element()
    }
}
