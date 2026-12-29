//! Compositor handling against stand-ins for `hyprctl` and `swaymsg`. None of
//! these connect to a compositor, and the Wayland fallback is off.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

struct Fake(PathBuf);

impl Fake {
    fn new(script: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "goshview-capture-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let body = format!("dir=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" >>\"$dir/log\"\n{script}");
        fs::write(dir.join("tool"), body).unwrap();
        Self(dir)
    }

    fn set(&self, file: &str, content: &str) {
        fs::write(self.0.join(file), content).unwrap();
    }

    fn tool(&self) -> Tool {
        Tool::script(&self.0.join("tool"))
    }

    fn hyprland(&self) -> Compositor {
        Compositor::new(Control::Hyprland(self.tool()), false)
    }

    fn sway(&self) -> Compositor {
        Compositor::new(Control::Sway(self.tool()), false)
    }

    /// The commands run since the last call, listings left out.
    fn commands(&self) -> Vec<String> {
        let log = fs::read_to_string(self.0.join("log")).unwrap_or_default();
        let _ = fs::remove_file(self.0.join("log"));
        log.lines()
            .filter(|l| *l != "-j monitors" && !l.ends_with("get_outputs"))
            .map(str::to_string)
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Keeps one optional headless monitor in the file `headless`. With a file
/// `lua`, behaves like a Hyprland configured in Lua.
const HYPRCTL: &str = r#"
real='{"name":"DP-1","x":0,"y":0,"width":800,"height":600,"refreshRate":60,"scale":1,"focused":true}'
apply() { # width height fps scale
    printf '{"name":"TAILREMOTE","x":800,"y":0,"width":%s,"height":%s,"refreshRate":%s,"scale":%s}' "$@" >"$dir/headless"
}
case "$*" in
"-j monitors")
    if [ -f "$dir/headless" ]; then echo "[$real,$(cat "$dir/headless")]"; else echo "[$real]"; fi ;;
"output create headless TAILREMOTE") apply 1920 1080 60 1; echo ok ;;
"output remove TAILREMOTE") rm -f "$dir/headless"; echo ok ;;
"keyword monitor "*)
    if [ -f "$dir/lua" ]; then echo "keyword can't work with non-legacy parsers."; exit 0; fi
    [ -f "$dir/stuck" ] && { echo ok; exit 0; }
    IFS=,; set -- $3; IFS='x@'; size=$2; scale=$4; set -- $size; apply "$1" "$2" "$3" "$scale"; echo ok ;;
"keyword cursor:invisible "*|"dispatch dpms on")
    if [ -f "$dir/lua" ]; then echo "unknown request"; else echo ok; fi ;;
"eval hl.monitor("*) apply 800 600 30 2.00; echo ok ;;
*) if [ -f "$dir/lua" ]; then echo ok; else echo "Invalid dispatcher"; fi ;;
esac
"#;

#[test]
fn hyprland_creates_resizes_and_removes() {
    let fake = Fake::new(HYPRCTL);
    let compositor = fake.hyprland();
    assert!(compositor.supports_virtual_display());
    assert_eq!(compositor.list_displays().unwrap().len(), 1);

    let output = compositor.ensure_headless(1280, 720, 30, 1.5).unwrap();
    assert_eq!(output.name, "TAILREMOTE");
    assert!(output.created);
    assert_eq!(
        fake.commands(),
        [
            "output create headless TAILREMOTE",
            "keyword monitor TAILREMOTE,1280x720@30,auto,1.50"
        ]
    );
    let listed = compositor.list_displays().unwrap();
    assert!(listed[1].headless && listed[1].width == 1280 && listed[1].refresh_hz == 30);

    let output = compositor.ensure_headless(0, 0, 0, f32::NAN).unwrap();
    assert!(!output.created);
    assert_eq!(
        fake.commands(),
        ["keyword monitor TAILREMOTE,1920x1080@60,auto,1.00"]
    );

    assert!(matches!(
        compositor.remove_headless("DP-1"),
        Err(Error::NotRemovable(_))
    ));
    assert_eq!(fake.commands(), Vec::<String>::new());
    compositor.remove_headless("virtual").unwrap();
    assert_eq!(fake.commands(), ["output remove TAILREMOTE"]);
    assert_eq!(compositor.list_displays().unwrap().len(), 1);
}

#[test]
fn hyprland_configured_in_lua_is_given_lua() {
    let fake = Fake::new(HYPRCTL);
    fake.set("lua", "");
    fake.hyprland().ensure_headless(800, 600, 30, 2.0).unwrap();
    assert_eq!(
        fake.commands(),
        [
            "output create headless TAILREMOTE",
            "keyword monitor TAILREMOTE,800x600@30,auto,2.00",
            "eval hl.monitor({output = \"TAILREMOTE\", mode = \"800x600@30\", \
             position = \"auto\", scale = 2.00})"
        ]
    );
}

#[test]
fn an_output_that_never_takes_its_mode_is_removed() {
    let fake = Fake::new(HYPRCTL);
    fake.set("stuck", "");
    let error = fake.hyprland().ensure_headless(800, 600, 30, 1.0);
    assert!(matches!(error, Err(Error::Timeout(_))), "{error:?}");
    assert_eq!(fake.commands().last().unwrap(), "output remove TAILREMOTE");
}

#[test]
fn hyprland_wakes_only_powered_off_monitors() {
    let fake = Fake::new(HYPRCTL);
    fake.hyprland().wake_displays();
    assert_eq!(fake.commands(), Vec::<String>::new());

    let off = r#"if [ "$*" = "-j monitors" ]; then echo '[{"dpmsStatus":false}]'; exit; fi"#;
    let fake = Fake::new(&format!("{off}\n{HYPRCTL}"));
    fake.hyprland().wake_displays();
    assert_eq!(
        fake.commands(),
        ["dispatch hl.dsp.dpms(\"on\")", "dispatch dpms on"]
    );
    fake.set("lua", "");
    fake.hyprland().wake_displays();
    assert_eq!(fake.commands(), ["dispatch hl.dsp.dpms(\"on\")"]);
}

#[test]
fn the_hyprland_pointer_stays_hidden_while_anyone_wants_it() {
    let fake = Fake::new(HYPRCTL);
    let compositor = fake.hyprland();
    let first = compositor.hide_cursor().unwrap();
    let second = compositor.hide_cursor().unwrap();
    assert_eq!(fake.commands(), ["keyword cursor:invisible true"]);
    drop(first);
    assert_eq!(fake.commands(), Vec::<String>::new());
    drop(second);
    assert_eq!(fake.commands(), ["keyword cursor:invisible false"]);

    fake.set("lua", "");
    drop(compositor.hide_cursor());
    assert_eq!(
        fake.commands(),
        [
            "keyword cursor:invisible true",
            "eval hl.config({cursor = {invisible = true}})",
            "keyword cursor:invisible false",
            "eval hl.config({cursor = {invisible = false}})",
        ]
    );
}

/// Creates HEADLESS-2, but refuses to give it a mode.
const BROKEN_SWAYMSG: &str = r#"
one='{"name":"HEADLESS-1","active":true,"current_mode":{"width":800,"height":600}}'
two='{"name":"HEADLESS-2","active":true,"current_mode":{"width":800,"height":600}}'
case "$*" in
*get_outputs) if [ -f "$dir/made" ]; then echo "[$one,$two]"; else echo "[$one]"; fi ;;
create_output) : >"$dir/made" ;;
"output HEADLESS-2 unplug") rm "$dir/made" ;;
*) exit 2 ;;
esac
"#;

#[test]
fn a_new_sway_output_that_refuses_its_mode_is_unplugged() {
    let fake = Fake::new(BROKEN_SWAYMSG);
    let compositor = fake.sway();
    assert!(compositor.ensure_headless(1280, 720, 60, 1.0).is_err());
    assert_eq!(
        fake.commands(),
        [
            "create_output",
            "output HEADLESS-2 mode 1280x720@60Hz scale 1.00",
            "output HEADLESS-2 unplug"
        ]
    );
    assert!(!compositor.is_headless("HEADLESS-2"));
}

#[test]
fn sway_only_removes_what_it_created() {
    let fake = Fake::new(BROKEN_SWAYMSG);
    let compositor = fake.sway();
    for name in ["", "virtual", "HEADLESS-1"] {
        assert!(matches!(
            compositor.remove_headless(name),
            Err(Error::NotRemovable(_))
        ));
    }
    assert_eq!(fake.commands(), Vec::<String>::new());
}

#[test]
fn a_failing_tool_without_fallback_is_an_error() {
    let fake = Fake::new("exit 1");
    assert!(fake.sway().list_displays().is_err());
    assert!(fake.hyprland().list_displays().is_err());
    let other = Compositor::new(Control::None, false);
    assert!(!other.supports_virtual_display());
    assert!(other.ensure_headless(800, 600, 60, 1.0).is_err());
    assert!(other.remove_headless("").is_err());
}

#[test]
#[ignore = "needs tools/headless.sh"]
fn the_wayland_listing_agrees_with_sway() {
    assert_eq!(
        std::env::var("GOSHVIEW_HEADLESS").as_deref(),
        Ok("1"),
        "run this through tools/headless.sh"
    );
    let swaymsg = Compositor::new(Control::Sway(Tool::new("swaymsg")), false);
    let wayland = Compositor::new(Control::None, true);
    let from_sway = swaymsg.list_displays().unwrap();
    let from_wayland = wayland.list_displays().unwrap();
    assert_eq!(from_sway.len(), from_wayland.len());
    for a in &from_sway {
        let b = from_wayland.iter().find(|b| b.id == a.id).unwrap();
        assert_eq!(
            (a.x, a.y, a.width, a.height, a.scale),
            (b.x, b.y, b.width, b.height, b.scale)
        );
    }
    assert!(from_wayland[0].primary);
}
