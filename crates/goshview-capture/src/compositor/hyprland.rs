//! Displays, headless outputs and settings through `hyprctl`.

use std::thread::sleep;
use std::time::Duration;

use goshview_media::Display;
use serde_json::Value;

use super::command::Tool;
use super::{HYPRLAND_HEADLESS_NAME, Mode, int, mark_primary};
use crate::Error;

/// Reads the reply to `hyprctl -j monitors`.
pub(crate) fn parse_monitors(json: &str, owned_sway: Option<&str>) -> Result<Vec<Display>, Error> {
    let list = monitors(json)?;
    let mut displays = Vec::new();
    for monitor in &list {
        if monitor["disabled"] == true {
            continue;
        }
        let name = monitor["name"].as_str().unwrap_or("");
        let description = monitor["description"].as_str().unwrap_or("");
        let width = int(&monitor["width"]).try_into().unwrap_or(0u32);
        let height = int(&monitor["height"]).try_into().unwrap_or(0u32);
        if name.is_empty() || width == 0 || height == 0 {
            continue;
        }
        displays.push(Display {
            id: name.into(),
            name: if description.is_empty() {
                name.into()
            } else {
                description.into()
            },
            x: int(&monitor["x"]) as i32,
            y: int(&monitor["y"]) as i32,
            width,
            height,
            refresh_hz: monitor["refreshRate"].as_f64().unwrap_or(0.0).round() as u32,
            scale: monitor["scale"].as_f64().unwrap_or(1.0) as f32,
            primary: monitor["focused"] == true,
            headless: name == HYPRLAND_HEADLESS_NAME || owned_sway == Some(name),
        });
    }
    mark_primary(&mut displays);
    Ok(displays)
}

fn monitors(json: &str) -> Result<Vec<Value>, Error> {
    match serde_json::from_str(json) {
        Ok(Value::Array(list)) => Ok(list),
        Ok(_) => Err(Error::Command("hyprctl monitors is not an array".into())),
        Err(e) => Err(Error::Command(format!("hyprctl monitors: {e}"))),
    }
}

fn any_powered_off(json: &str) -> Result<bool, Error> {
    Ok(monitors(json)?.iter().any(|monitor| {
        let dpms = &monitor["dpmsStatus"];
        *dpms == false || dpms.as_i64() == Some(0)
    }))
}

/// Whether a request was carried out. `hyprctl` can exit successfully while
/// the reply says otherwise, for instance when the configuration is in Lua and
/// the request is in the older syntax.
fn accepted(reply: Result<String, Error>) -> bool {
    reply.is_ok_and(|text| text.trim() == "ok")
}

impl super::Inner {
    pub(super) fn hypr_list(&self, hyprctl: &Tool) -> Result<Vec<Display>, Error> {
        let json = hyprctl.run(&["-j", "monitors"])?;
        let owned = super::lock(&self.owned_sway).clone();
        parse_monitors(&json, owned.as_deref())
    }

    pub(super) fn hypr_ensure(&self, hyprctl: &Tool, mode: Mode) -> Result<(String, bool), Error> {
        let name = HYPRLAND_HEADLESS_NAME;
        let exists = self.hypr_list(hyprctl)?.iter().any(|d| d.id == name);
        if !exists {
            hyprctl.run(&["output", "create", "headless", name])?;
        }

        let Mode {
            width,
            height,
            fps,
            scale,
        } = mode;
        let rule = format!("{name},{width}x{height}@{fps},auto,{scale:.2}");
        if !accepted(hyprctl.run(&["keyword", "monitor", &rule])) {
            let lua = format!(
                "hl.monitor({{output = \"{name}\", mode = \"{width}x{height}@{fps}\", \
                 position = \"auto\", scale = {scale:.2}}})"
            );
            if let Err(error) = hyprctl.run(&["eval", &lua]) {
                if !exists {
                    let _ = self.hypr_remove(hyprctl, name);
                }
                return Err(error);
            }
        }

        // Hyprland takes a moment to publish the new mode.
        for _ in 0..20 {
            let matches = |d: &Display| {
                d.id == name
                    && d.width == width
                    && d.height == height
                    && d.refresh_hz.abs_diff(fps) <= 1
                    && (d.scale - scale).abs() < 0.05
            };
            if self.hypr_list(hyprctl).is_ok_and(|l| l.iter().any(matches)) {
                return Ok((name.into(), !exists));
            }
            sleep(Duration::from_millis(50));
        }
        if !exists {
            let _ = self.hypr_remove(hyprctl, name);
        }
        Err(Error::Timeout(format!(
            "{name} to be {width}x{height}@{fps} at scale {scale:.2}"
        )))
    }

    /// Removes the headless output. `name` may be empty or `virtual` to mean
    /// it.
    pub(super) fn hypr_remove(&self, hyprctl: &Tool, name: &str) -> Result<(), Error> {
        if !(name.is_empty() || name == "virtual" || name == HYPRLAND_HEADLESS_NAME) {
            return Err(Error::NotRemovable(name.into()));
        }
        hyprctl.run(&["output", "remove", HYPRLAND_HEADLESS_NAME])?;
        Ok(())
    }

    pub(super) fn hypr_wake(&self, hyprctl: &Tool) {
        let powered_off = hyprctl
            .run(&["-j", "monitors"])
            .and_then(|json| any_powered_off(&json));
        if matches!(powered_off, Ok(false)) {
            return;
        }
        if !accepted(hyprctl.run(&["dispatch", "hl.dsp.dpms(\"on\")"])) {
            let _ = hyprctl.run(&["dispatch", "dpms", "on"]);
        }
    }

    /// Hides or shows the pointer on every Hyprland monitor.
    pub(super) fn hypr_set_cursor_invisible(&self, hyprctl: &Tool, invisible: bool) {
        let value = if invisible { "true" } else { "false" };
        if !accepted(hyprctl.run(&["keyword", "cursor:invisible", value])) {
            let lua = format!("hl.config({{cursor = {{invisible = {value}}}}})");
            let _ = hyprctl.run(&["eval", &lua]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_enabled_monitors() {
        let json = r#"[
          {"name": "eDP-1", "description": "Panel", "disabled": false, "focused": false,
           "x": 0, "y": 0, "width": 2560, "height": 1600, "refreshRate": 165.00400,
           "scale": 1.6, "dpmsStatus": true},
          {"name": "DP-2", "disabled": true, "width": 1920, "height": 1080},
          {"name": "TAILREMOTE", "description": "", "focused": true, "x": 1600, "y": -20,
           "width": 1920, "height": 1080, "refreshRate": 59.95, "scale": 1.0}
        ]"#;
        let out = parse_monitors(json, None).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "Panel");
        assert_eq!(out[0].refresh_hz, 165);
        assert_eq!(out[0].scale, 1.6);
        assert!(!out[0].primary && !out[0].headless);
        assert_eq!(out[1].name, "TAILREMOTE");
        assert_eq!((out[1].x, out[1].y, out[1].refresh_hz), (1600, -20, 60));
        assert!(out[1].primary && out[1].headless);
    }

    #[test]
    fn detects_powered_off_monitors() {
        assert!(!any_powered_off(r#"[{"dpmsStatus": true}, {"dpmsStatus": 1}, {}]"#).unwrap());
        assert!(any_powered_off(r#"[{"dpmsStatus": false}]"#).unwrap());
        assert!(any_powered_off(r#"[{"dpmsStatus": 0}]"#).unwrap());
        assert!(any_powered_off("{}").is_err());
    }
}
