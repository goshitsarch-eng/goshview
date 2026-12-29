//! Displays and headless outputs through `swaymsg`.

use std::thread::sleep;
use std::time::Duration;

use goshview_media::Display;
use serde_json::Value;

use super::command::Tool;
use super::{Mode, int, lock, mark_primary};
use crate::Error;

/// Reads the reply to `get_outputs`. `owned` is the headless output this
/// process created, which is the only one reported as headless.
pub(crate) fn parse_outputs(json: &str, owned: Option<&str>) -> Result<Vec<Display>, Error> {
    let root: Value = serde_json::from_str(json)
        .map_err(|e| Error::Command(format!("swaymsg output list: {e}")))?;
    let list = root
        .as_array()
        .ok_or_else(|| Error::Command("swaymsg output list is not an array".into()))?;

    let mut displays = Vec::new();
    for output in list {
        if output["active"] != true {
            continue;
        }
        let name = output["name"].as_str().unwrap_or("");
        let description = output["description"].as_str().unwrap_or("");
        let mode = &output["current_mode"];
        let width = int(&mode["width"]).try_into().unwrap_or(0u32);
        let height = int(&mode["height"]).try_into().unwrap_or(0u32);
        if name.is_empty() || width == 0 || height == 0 {
            continue;
        }
        let millihertz = int(&mode["refresh"]).max(0);
        let scale = output["scale"].as_f64().unwrap_or(1.0) as f32;
        displays.push(Display {
            id: name.into(),
            name: if description.is_empty() {
                name.into()
            } else {
                description.into()
            },
            x: int(&output["rect"]["x"]) as i32,
            y: int(&output["rect"]["y"]) as i32,
            width,
            height,
            refresh_hz: ((millihertz + 500) / 1000) as u32,
            scale: if scale > 0.0 { scale } else { 1.0 },
            primary: output["focused"] == true,
            headless: owned == Some(name),
        });
    }
    mark_primary(&mut displays);
    Ok(displays)
}

impl super::Inner {
    pub(super) fn sway_list(&self, swaymsg: &Tool) -> Result<Vec<Display>, Error> {
        let json = swaymsg.run(&["-r", "-t", "get_outputs"])?;
        let owned = lock(&self.owned_sway).clone();
        parse_outputs(&json, owned.as_deref())
    }

    /// Creates the headless output, or reuses the one made earlier, and gives
    /// it `mode`. Returns its name and whether it is new.
    pub(super) fn sway_ensure(&self, swaymsg: &Tool, mode: Mode) -> Result<(String, bool), Error> {
        let before = self.sway_list(swaymsg)?;
        let listed = |list: &[Display], name: &str| list.iter().any(|d| d.id == name);

        let owned = lock(&self.owned_sway).clone();
        let (name, created) = match owned {
            Some(name) if listed(&before, &name) => (name, false),
            _ => {
                *lock(&self.owned_sway) = None;
                swaymsg.run(&["create_output"])?;
                let name = self.sway_find_new(swaymsg, &before)?;
                *lock(&self.owned_sway) = Some(name.clone());
                (name, true)
            }
        };

        let mode_arg = format!("{}x{}@{}Hz", mode.width, mode.height, mode.fps);
        let scale_arg = format!("{:.2}", mode.scale);
        let applied = swaymsg
            .run(&["output", &name, "mode", &mode_arg, "scale", &scale_arg])
            .and_then(|_| {
                for _ in 0..20 {
                    let list = self.sway_list(swaymsg)?;
                    let matches = |d: &Display| {
                        d.id == name
                            && d.width == mode.width
                            && d.height == mode.height
                            && (d.scale - mode.scale).abs() < 0.05
                    };
                    if list.iter().any(matches) {
                        return Ok(());
                    }
                    sleep(Duration::from_millis(50));
                }
                Err(Error::Timeout(format!(
                    "{name} to be {mode_arg} at scale {scale_arg}"
                )))
            });
        match applied {
            Ok(()) => Ok((name, created)),
            Err(error) => {
                if created {
                    let _ = self.sway_remove(swaymsg, &name);
                }
                Err(error)
            }
        }
    }

    fn sway_find_new(&self, swaymsg: &Tool, before: &[Display]) -> Result<String, Error> {
        for _ in 0..10 {
            if let Ok(after) = self.sway_list(swaymsg)
                && let Some(new) = after
                    .iter()
                    .find(|a| a.id.starts_with("HEADLESS-") && !before.iter().any(|b| b.id == a.id))
            {
                return Ok(new.id.clone());
            }
            sleep(Duration::from_millis(20));
        }
        Err(Error::Command(
            "swaymsg create_output produced no new HEADLESS output".into(),
        ))
    }

    /// Unplugs the output this process created. `name` may be empty or
    /// `virtual` to mean that one.
    pub(super) fn sway_remove(&self, swaymsg: &Tool, name: &str) -> Result<(), Error> {
        let not_removable = || Error::NotRemovable(name.into());
        let owned = lock(&self.owned_sway).clone().ok_or_else(not_removable)?;
        if !(name.is_empty() || name == "virtual" || name == owned) {
            return Err(not_removable());
        }
        swaymsg.run(&["output", &owned, "unplug"])?;
        let mut current = lock(&self.owned_sway);
        if current.as_deref() == Some(owned.as_str()) {
            *current = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from linux/tests/test_sway_displays.c.
    const SAMPLE: &str = r#"[
      {"name": "DP-1", "active": true, "focused": false,
       "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080},
       "current_mode": {"width": 3840, "height": 2160, "refresh": 59997}, "scale": 2.0},
      {"name": "HDMI-A-1", "active": false, "focused": false,
       "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080},
       "current_mode": {"width": 1920, "height": 1080, "refresh": 60000}, "scale": 1.0},
      {"name": "HEADLESS-1", "active": true, "focused": false,
       "rect": {"x": 1920, "y": 0, "width": 1280, "height": 720},
       "current_mode": {"width": 1280, "height": 720, "refresh": 0}, "scale": 1.0},
      {"name": "HEADLESS-2", "active": true, "focused": true,
       "rect": {"x": 3200, "y": 0, "width": 393, "height": 852},
       "current_mode": {"width": 1180, "height": 2556, "refresh": 60000}, "scale": 3.0}
    ]"#;

    #[test]
    fn parses_active_outputs() {
        let out = parse_outputs(SAMPLE, Some("HEADLESS-2")).unwrap();
        assert_eq!(out.len(), 3);

        assert_eq!(out[0].id, "DP-1");
        assert_eq!((out[0].x, out[0].y), (0, 0));
        assert_eq!((out[0].width, out[0].height), (3840, 2160));
        assert_eq!(out[0].refresh_hz, 60);
        assert_eq!(out[0].scale, 2.0);
        assert!(!out[0].primary && !out[0].headless);

        assert_eq!(out[1].id, "HEADLESS-1");
        assert_eq!((out[1].x, out[1].y), (1920, 0));
        assert_eq!((out[1].width, out[1].height), (1280, 720));
        assert_eq!(out[1].refresh_hz, 0);
        assert!(!out[1].primary && !out[1].headless);

        assert_eq!(out[2].id, "HEADLESS-2");
        assert_eq!((out[2].x, out[2].y), (3200, 0));
        assert_eq!((out[2].width, out[2].height), (1180, 2556));
        assert_eq!(out[2].refresh_hz, 60);
        assert_eq!(out[2].scale, 3.0);
        assert!(out[2].primary && out[2].headless);

        let out = parse_outputs(SAMPLE, None).unwrap();
        assert!(out.iter().all(|d| !d.headless));
    }

    #[test]
    fn the_first_output_is_primary_when_none_is_focused() {
        let json = r#"[{"name": "HEADLESS-1", "active": true, "focused": false,
            "rect": {"x": 0, "y": 0}, "scale": 2.0,
            "current_mode": {"width": 2560, "height": 1440, "refresh": 120000}}]"#;
        let out = parse_outputs(json, Some("HEADLESS-1")).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].refresh_hz, 120);
        assert!(out[0].primary && out[0].headless);
    }

    #[test]
    fn rejects_what_is_not_an_output_list() {
        assert!(parse_outputs("{}", None).is_err());
        assert!(parse_outputs("", None).is_err());
        assert!(parse_outputs("[]", None).unwrap().is_empty());
    }
}
