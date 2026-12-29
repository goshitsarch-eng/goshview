//! How the window looks, and where it was: kept in `window.json` beside the
//! viewer's other settings, apart from what it remembers about hosts.

use goshui::platform::{Store, WindowPlace};
use goshui::theme::{Appearance, CarbonTheme, DisplaySettings};
use serde::{Deserialize, Serialize};

/// The name of the file, without `.json`. Not `settings`, which is the host's.
pub const NAME: &str = "window";

/// Which theme the window takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The light or the dark one, as the system says.
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub display: DisplaySettings,
    /// The light theme that was chosen, by its identifier, kept while the
    /// window is always dark.
    light: String,
    /// The same for dark.
    dark: String,
    pub window: Option<WindowPlace>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            display: DisplaySettings::default(),
            light: CarbonTheme::G10.id().to_owned(),
            dark: CarbonTheme::G100.id().to_owned(),
            window: None,
        }
    }
}

impl Preferences {
    /// What is stored, or the defaults if nothing is or it cannot be read.
    pub fn load(store: Option<&Store>) -> Self {
        store
            .and_then(|store| {
                let stored = store.load(NAME);
                stored
                    .inspect_err(|error| eprintln!("goshview: cannot read settings: {error:#}"))
                    .ok()?
            })
            .unwrap_or_default()
    }

    pub fn mode(&self) -> Mode {
        match self.display.appearance {
            Appearance::Fixed { theme } if theme.is_dark() => Mode::Dark,
            Appearance::Fixed { .. } => Mode::Light,
            _ => Mode::System,
        }
    }

    pub fn light(&self) -> CarbonTheme {
        CarbonTheme::from_id(&self.light)
            .filter(|theme| !theme.is_dark())
            .unwrap_or(CarbonTheme::G10)
    }

    pub fn dark(&self) -> CarbonTheme {
        CarbonTheme::from_id(&self.dark)
            .filter(|theme| theme.is_dark())
            .unwrap_or(CarbonTheme::G100)
    }

    pub fn set_mode(&mut self, mode: Mode) {
        let (light, dark) = (self.light(), self.dark());
        self.display.appearance = match mode {
            Mode::System => Appearance::System { light, dark },
            Mode::Light => Appearance::Fixed { theme: light },
            Mode::Dark => Appearance::Fixed { theme: dark },
        };
    }

    /// Takes `theme` for light or for dark, whichever it is.
    pub fn set_theme(&mut self, theme: CarbonTheme) {
        let mode = self.mode();
        if theme.is_dark() {
            self.dark = theme.id().to_owned();
        } else {
            self.light = theme.id().to_owned();
        }
        self.set_mode(mode);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_mode_keeps_the_themes_chosen_for_the_others() {
        let mut preferences = Preferences::default();
        assert_eq!(preferences.mode(), Mode::System);
        preferences.set_theme(CarbonTheme::White);
        preferences.set_theme(CarbonTheme::G90);
        assert_eq!(
            preferences.display.appearance,
            Appearance::System {
                light: CarbonTheme::White,
                dark: CarbonTheme::G90
            }
        );
        preferences.set_mode(Mode::Dark);
        assert_eq!(
            preferences.display.appearance,
            Appearance::Fixed {
                theme: CarbonTheme::G90
            }
        );
        // Choosing the light theme while dark does not turn the window light.
        preferences.set_theme(CarbonTheme::G10);
        assert_eq!(preferences.mode(), Mode::Dark);
        preferences.set_mode(Mode::Light);
        assert_eq!(
            preferences.display.appearance,
            Appearance::Fixed {
                theme: CarbonTheme::G10
            }
        );
    }

    #[test]
    fn they_return_and_leave_the_hosts_settings_alone() {
        let folder = std::env::temp_dir().join(format!("goshview-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("settings.json"), "the host's").unwrap();
        let store = Store::at(&folder);
        assert_eq!(Preferences::load(Some(&store)), Preferences::default());

        let mut preferences = Preferences::default();
        preferences.set_mode(Mode::Light);
        preferences.display.scale = 1.5;
        preferences.display.high_contrast = true;
        store.save(NAME, &preferences).unwrap();
        assert_eq!(Preferences::load(Some(&store)), preferences);
        assert_eq!(
            std::fs::read_to_string(folder.join("settings.json")).unwrap(),
            "the host's"
        );

        // A file that cannot be read gives the defaults, not an error.
        std::fs::write(folder.join("window.json"), "{").unwrap();
        let _ = std::fs::remove_file(folder.join("window.json.bak"));
        let _ = Preferences::load(Some(&store));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
