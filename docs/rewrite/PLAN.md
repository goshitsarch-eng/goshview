# goshview rewrite plan

goshview is a fork of [TailRemote](https://github.com/LewisOrton/tailremote)
(AGPL-3.0, by Lewis Orton), rewritten in Rust with [GPUI](https://gpui.rs). Its
window is built with GoshUI-GPUI.

## Decisions

| Topic | Decision |
| :--- | :--- |
| Platforms | Linux, macOS and Windows hosts |
| Viewer | A native GPUI viewer replaces the browser viewer. Phones and tablets are no longer supported. |
| WebRTC | TailRTC is ported to Rust by hand, before the hosts |
| Toolchain | Rust 1.101.0, edition 2024, GoshUI-GPUI 1.0.0 (GPUI Kit 1.1.0, GPUI 0.3) |
| License | AGPL-3.0, inherited from TailRemote |

## Consequences of a native viewer

TailRTC only sends media. The browser did everything on the receiving side, so
goshview has to write it: SDP offer, DTLS client, SRTP receive, RTP
reassembly, loss and bandwidth feedback, Opus decode, video decode, rendering
and input capture.

## Stages

Each stage ends with passing tests. The original C, C++ and Swift stays in the
tree as the reference until the Rust replacement for it is proven.

1. **Engine** (`goshview-rtc`, `goshview-opus`): port TailRTC and TailOpus,
   with their tests, checking output against the C code.
2. **Sessions**: sending and receiving peers. Exit test: two Rust peers, and a
   Rust viewer against the C host, exchange video, audio and data over UDP.
3. **Linux host**: capture, encode, input, audio, clipboard, file transfer,
   signaling server, settings, CLI.
4. **Viewer**: decode, render, input, connection list.
5. **Desktop UI**: GPUI host panel, replacing the hand-drawn Wayland, AppKit
   and Win32 panels.
6. **macOS and Windows hosts**.
7. **Removal and packaging**: delete the replaced sources, rename the
   remaining TailRemote assets, package all three platforms.

## Status

- Stage 1: done. Both ports were compared with the C code by differential
  tests. When `shared/TailOpus.c` is removed, `THIRD_PARTY_LICENSES.md` needs
  updating.
- Stage 2: done. The exit test passes, including H.265 and repair of lost
  packets; rerun it with `crates/goshview-rtc/tests/c_host/run.sh`.

- Stage 3: a viewer can connect to `goshview-host` on sway and see, control
  and share a clipboard with it (`crates/goshview-host/tests/desktop.rs`). It
  sends what the computer plays (`goshview-audio`,
  `crates/goshview-host/tests/sound.rs`), so far only from a null sink, not from
  sound hardware.
  On KDE Plasma and GNOME, `goshview-portal` captures through the ScreenCast
  portal and PipeWire and controls through the RemoteDesktop portal. Capture is
  tested with xdg-desktop-portal-wlr, input only against a fake portal and EIS
  server: neither has run on a real KDE or GNOME session.

- Stage 5, on Linux: the `goshview` window manages sharing as TailRemote's
  panel does, and `goshview-host` has its commands. Both talk to a running host
  through `goshview-server::local`, and to systemd through
  `goshview-server::service`. The window has been driven in a headless session.
  Starting the service and starting at login have only met a stand-in
  `systemctl`, and Wake-on-LAN only a dummy network card. Left out: in-app
  updates (there are no releases to fetch), Omarchy theming, opening an AI
  command line with the troubleshooting prompt (it is copied instead) and the
  XDG autostart fallback for systems without systemd.

- The window was rebuilt on GoshUI-GPUI on 2026-12-29: see
  [the report](../MODERNIZATION-REPORT.md). GoshUI-GPUI is private and not
  licensed for redistribution, so builds of the window cannot be handed out
  until that changes. Settle it before stage 7's packaging.

- Stage 4: the viewer (`goshview`) lists the machines on the tailnet that run a
  host (`goshview --list` prints them), connects on a click, shows the host's picture, plays
  its sound, sends pointer and keys, switches displays and passes clipboard
  text. It refuses a host that shares the very screen it is on.
  `tools/e2e.sh` drives it against `goshview-host`, each in its own headless
  compositor with its own PipeWire.

  Against the original hosts: the same checks passed by hand with the Linux C
  host in direct network mode. Over Tailscale, watch-only sessions with a macOS
  and a Windows host decoded every frame and received sound. The viewer then
  worked from a GNOME desktop against a Windows host (picture, mouse and
  keyboard, 2026-12-28). Input to a macOS host, clipboard and display switching
  are not yet confirmed.

  Windows and macOS hosts are stricter than the Linux one: they need an `Origin`
  header on every change, and Windows rejects a whole number written with a
  decimal point. Test requests against their sources, not only the C host.

  Video is decoded on the GPU through VA-API, H.264 and H.265, and H.264 by
  OpenH264 where that cannot be done. The tests require both to give identical
  H.264 pictures, and H.265 pictures identical to a reference decoder's; see
  `tools/hevc-conformance.sh`. There is no H.265 on macOS (VideoToolbox is
  only driven for H.264) or Windows yet, and none in software anywhere: a
  viewer that cannot decode it does not ask for it, and one whose decoder
  fails on it connects again with H.264 only.

  The viewer lowers the frame rate it asks of a host when the host's target
  bitrate is too low for a sharp picture at the size sent (`pace.rs`), through
  `POST /api/sessions/{id}/stream`, which every host applies while streaming.
  It has only been tried on an Apple M5 with the v4l2-request driver, not on
  Intel, AMD or NVIDIA. In the build container on that machine, the GPU tests
  need `LIBVA_DRIVERS_PATH=/run/host/usr/lib64/dri` and
  `LIBVA_DRIVER_NAME=v4l2_request`. Colour conversion (`yuv` crate) and the
  upload of each picture to GPUI are still on the CPU.

Not yet done in the viewer:

- Hosts reachable only by the direct network are not listed (they announce
  themselves as `_tailremote._tcp`).

- Sound off Linux, and keeping it in step with the picture: each plays as it
  arrives.
- Shortcuts the local compositor takes for itself, such as Super or Alt+Tab,
  do not reach the host.
- Off Wayland, keys are guessed from their names as if the layout were US.
  Virtual keyboards with keymaps of their own would send wrong keys anywhere.
- Text from input methods and pointer lock.
- Files: pasting what was sent into the host's focused window, and dropping
  it at a place on the host's screen. Sent files go to Downloads.
- Hiding the local pointer: GPUI has no such cursor style.
- It has not run on KDE. Since the rebuild it has not run on a real GNOME
  session either, only in a headless mutter.

Tokens of remembered hosts are kept unencrypted in
`~/.config/goshview/viewer.json`, readable by its owner only.

Not yet done in the Linux host, compared with the C:

- KDE and GNOME: virtual displays through the portal, the clipboard (GNOME
  offers no data-control protocol, so it needs the Clipboard portal), DMA-BUF
  and HDR capture, and matching the viewer's cursor to the pointer's shape.
  Hyprland is only tested against a stand-in `hyprctl`.
- Hardware encoding other than through VA-API, HDR and DMA-BUF capture.
  VA-API encodes H.264 and H.265 on the GPU where its driver writes the
  stream's headers itself; a driver that wants them ready made is passed over
  for software H.264, and then there is no H.265. It has only been tried on an
  Apple M5 with the v4l2-request driver, not on Intel, AMD or NVIDIA.
- Files: only uploads to Downloads and Desktop, and downloads of what is on
  the clipboard when a viewer asks. Not yet: telling viewers when files are
  copied (frame `0x13`), uploads to the clipboard or to a folder under the
  pointer, drop targets, and drag and drop onto the host's windows.
- Screen lock detection and remote unlock, sleep inhibition, stylus input,
  text-focus reports and the Omarchy theme.
- Rotated displays are captured sideways.

Not yet done in the engine:

- SRTP and SCTP keys are not wiped from memory when a session ends, as the C
  code does.
- A data channel association that never finishes its handshake is not retried.
- The C sources have the same two SCTP gaps: a restarted association is not
  adopted, and a stale cookie is resent until the server rejects it.

## Viewer findings

About GoshUI-GPUI 1.0.0 and GPUI 0.3:

- A GPUI window that was opened full screen does not shrink on leaving it, on
  Wayland: the compositor names no size and GPUI has none of its own to go back
  to.
- A running stream takes 30, 60, 90 or 120 frames a second. Hosts answer OK to
  anything else and ignore it.
- GoshUI's menus have the key context `GoshMenu`. A session intercepts every
  keystroke, so it has to stand back while one is open.
- A `Header` that is a title bar keeps its end controls and cuts its start. On
  GNOME the window's own buttons take about 100 px of it.
- A `ContentSwitcher` fills the width it is given; give it one.

- Video can be shown by painting a new `RenderImage` (B, G, R, A) per frame
  and releasing the previous one with `Window::drop_image`.
- GPUI reports logical key names only, but the host needs physical key codes.
  On Wayland, a second `wl_keyboard` bound on GPUI's own connection (through its
  raw display handle) receives them. X11, macOS and Windows will each need
  their own source.
- The Opus decoder the tests use, `opus-pure`, is pure Rust and matches
  libopus, but is new, has one author and would parse network data. Keep the
  decoder behind a wrapper so libopus bindings can replace it.

## Testing limits

Capture, input and sound tests run inside `tools/headless.sh`, a private
compositor, D-Bus and PipeWire with no hardware attached, so they cannot reach
the desktop of the person running them. The portal tests also need
xdg-desktop-portal, xdg-desktop-portal-wlr, swaybg and gdbus; they start their
own copies on the private bus.

Building the host needs the PipeWire headers and libclang, and running it needs
`libpipewire-0.3` on every desktop, sway included.

Development happens on Linux aarch64. macOS and Windows code can be
type-checked here with `cargo check --target`, but cannot be run or verified
until it is built and tried on those systems. Both programs type-check for
`x86_64-pc-windows-gnu` (with Fedora's `mingw64-gcc`) and link. The window so
linked cannot draw: off Windows, GPUI puts placeholders where its shaders go,
and refuses a release build, so Windows builds have to be made on Windows.

macOS 27 on Apple silicon has built and tested the viewer: VideoToolbox gives
the very pictures OpenH264 gives (`goshview-codec/tests/fixture.rs`), and the
app opens, and quits saving its place. It has not been tried against a host
from there. `cargo test --workspace` does not pass on a Mac: tests that compare
declarations with C headers, or that need openh264 or x264, fail without them,
and the server's tests use loopback addresses such as `127.0.0.2`, which macOS
does not have. One viewer test is skipped there, because GPUI's test platform
crashes on quit.

On both systems the window has no sound yet and reads keys as those of a US
keyboard. On Windows it also needs openh264 beside it to show a picture. The
host there does nothing yet: capture, encoding, input, sound, clipboard and the
service are all to be written.
