# goshview

A remote desktop written in Rust, with a native viewer built on
[GPUI](https://gpui.rs).

goshview is a fork of [TailRemote](https://github.com/LewisOrton/tailremote) by
Lewis Orton, rewritten in Rust. It speaks TailRemote's protocol, so its viewer
also controls computers that run the original TailRemote host.

**This is early, unfinished software.** It has been built and tried on Linux
(Fedora 45, aarch64) only.

## What there is

| Program | What it does | Runs on |
| :--- | :--- | :--- |
| `goshview` | Viewer: see and control another computer | Linux (Wayland) |
| `goshview-host` | Host: share this computer | Linux (Wayland) |

To share a macOS or Windows computer, run the original
[TailRemote](https://github.com/LewisOrton/tailremote) on it. The Rust hosts for
those are not written yet.

The viewer lists the machines on your tailnet that are sharing their screen and
connects on a click. It carries picture, sound, mouse, keyboard and clipboard
text, and switches between displays.

What has been tried so far:

| The viewer with | Tried |
| :--- | :--- |
| TailRemote on Windows | Picture, mouse and keyboard, from a GNOME desktop; sound arrives |
| TailRemote on macOS | Picture and sound arrive; mouse and keyboard not yet |
| TailRemote on Linux | In a test desktop, direct network mode: picture, sound, mouse, keyboard |
| `goshview-host` | In a test desktop (sway): picture, sound, mouse, keyboard, clipboard |

`goshview-host` shares sway and Hyprland desktops directly, and GNOME and KDE
Plasma through the desktop portals. **It has not yet run on a real GNOME or KDE
session**, and Hyprland support has only met a stand-in.

## Not there yet

- No browser viewer: web browsers, phones and tablets cannot connect to
  `goshview-host`.
- Host: no settings window, file transfer, hardware video encoding, H.265 or
  HDR. No clipboard on GNOME. Rotated displays arrive sideways.
- Viewer: shortcuts your desktop keeps for itself (Super, Alt+Tab) are not sent
  on. It has no title bar on GNOME (Super+drag moves it, Alt+F4 closes it).
  Video is decoded in software. It cannot wake a sleeping machine. It has never
  been compiled for macOS or Windows.

## Before you share a computer

- `goshview-host` **does not notice a locked screen**, so it does not turn
  viewers away then, as TailRemote does.
- Over Tailscale, anyone your tailnet's rules let reach port 7443 can control the
  computer. Nothing asks you to approve a connection.
- `--direct` mode is unencrypted HTTP, so anyone watching the network can take
  the token. Use it only on a network you trust.
- The viewer keeps the tokens of hosts it remembers unencrypted in
  `~/.config/goshview/viewer.json`, readable only by you.

## Build

You need Rust 1.101.0 (rustup picks it up from `rust-toolchain.toml`), a C
compiler and some headers. These Fedora packages were present where it is built;
a clean system has not been tried.

```sh
sudo dnf install gcc clang cmake pkgconf wayland-devel libxkbcommon-devel \
    libxkbcommon-x11-devel libxcb-devel openssl-devel pipewire-devel \
    fontconfig-devel freetype-devel alsa-lib-devel vulkan-loader-devel
cargo build --release
```

Running it needs:

- `libopenh264` (Fedora's `openh264`; the `noopenh264` stand-in does not work)
- PipeWire
- a Vulkan driver, for the viewer
- Tailscale, for the machine list and for Tailscale mode

## Run

```sh
target/release/goshview                  # pick a machine and click it
target/release/goshview --list           # print the machines found
target/release/goshview ADDRESS          # connect straight to one

target/release/goshview-host             # share over Tailscale
target/release/goshview-host --direct    # share on the local network, with a token
```

In Tailscale mode the host runs `tailscale serve` to offer itself on port 7443,
which needs HTTPS certificates enabled for your tailnet.
`goshview-host --help` lists the other options.

## Test

```sh
cargo test --workspace    # whatever needs no desktop
tools/test.sh             # everything, inside a private headless sway
```

`tools/test.sh` also needs sway, swaybg, WirePlumber, grim, wev,
xdg-desktop-portal, xdg-desktop-portal-wlr and gdbus.

## Where things are

| Path | What it holds |
| :--- | :--- |
| `crates/goshview-viewer` | The viewer |
| `crates/goshview-client` | Finding and connecting to hosts |
| `crates/goshview-host` | The Linux host |
| `crates/goshview-server` | The host's signaling and access control |
| `crates/goshview-rtc` | WebRTC, ported from TailRTC |
| `crates/goshview-proto` | The messages between host and viewer |
| `crates/goshview-capture`, `-portal`, `-input` | Screen capture and input |
| `crates/goshview-audio`, `-codec`, `-opus`, `-media` | Sound and video |
| [`docs/rewrite/PLAN.md`](docs/rewrite/PLAN.md) | The plan and where it stands |

`linux/`, `macos/`, `windows/`, `tailrtc/`, `shared/`, `web/`, `scripts/` and
`tests/` are TailRemote's original code, kept for reference until it is replaced.
Their documents, and `SKILL.md` and `CHANGELOG.md`, describe TailRemote rather
than goshview. Do not send reports about goshview to the addresses in them; see
[SECURITY.md](SECURITY.md).

## License

[AGPL-3.0](LICENSE), as TailRemote is. goshview is not affiliated with or
endorsed by Lewis Orton or Tailscale Inc. See also
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
