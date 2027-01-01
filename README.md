# goshview

[Windows and Linux releases](https://github.com/goshitsarch-eng/goshview/releases) · [Build status](https://github.com/goshitsarch-eng/goshview/actions/workflows/desktop.yml)

A remote desktop written in Rust, with a native window built with GoshUI-GPUI
1.0.0 on [GPUI](https://gpui.rs): IBM's Carbon design, light and dark, on your
own network.

goshview is an independent Rust project derived from
[TailRemote](https://github.com/LewisOrton/tailremote) by Lewis Orton. It speaks TailRemote's protocol, so its viewer
also controls computers that run the original TailRemote host.

goshview also adds an optional **password**: a host can ask viewers for one you
choose, on top of your tailnet's access rules or the passcode of direct network
mode. See [Password](#password).

**This is early, unfinished software.** GitHub Actions builds Windows and Linux
for x64 and ARM64. Graphical testing has focused on Linux ARM64.

**You cannot build the window without access to GoshUI-GPUI**, a private
repository with no public licence. See [Build](#build).

## Screenshots

| Light | Dark |
| :---: | :---: |
| ![The computers found on the network, light](docs/screenshots/main-light.png) | ![The computers found on the network, dark](docs/screenshots/main-dark.png) |
| ![Viewing another computer, light](docs/screenshots/session-light.png) | ![Viewing another computer, dark](docs/screenshots/session-dark.png) |
| ![Sharing this computer, light](docs/screenshots/sharing-light.png) | ![Sharing this computer, dark](docs/screenshots/sharing-dark.png) |
| ![Settings, light](docs/screenshots/settings-light.png) | ![Settings, dark](docs/screenshots/settings-dark.png) |
| ![A host asking for its password, light](docs/screenshots/password-light.png) | ![A host asking for its password, dark](docs/screenshots/password-dark.png) |

Taken from the running window in a headless desktop. The computers listed are
invented (`cargo run -p goshview-viewer --example demo`); the session is a real
one, with a throwaway host on the same machine.

## What there is

| Program | What it does | Runs on |
| :--- | :--- | :--- |
| `goshview` | See and control another computer, and manage sharing this one | Linux (Wayland) |
| `goshview-host` | Host: share this computer | Linux (Wayland) |

To share a macOS or Windows computer, run the original
[TailRemote](https://github.com/LewisOrton/tailremote) on it. The Rust hosts for
those are not written yet.

The viewer lists the machines on your tailnet that are sharing their screen and
connects on a click. It carries picture, sound, mouse, keyboard and clipboard
text, [sends and fetches files](#files), switches between displays, and can
[keep a computer's password](#saved-passwords) and type it there for you. It shows how long each machine takes to
answer, and can wake sleeping ones.

The same window shares this computer, as TailRemote's does: start and stop the
host, start it at login, copy its address or scan it as a QR code, share on the
local network with a token or [without one](#by-ip-address-without-tailscale),
set a password, and see who is connected. Making a new token and removing a
password ask first.

### Appearance and keyboard

Settings holds the theme (follow the system, light or dark), which of Carbon's
six themes each uses, high contrast, three densities, an interface scale from
75% to 300%, reduced motion and whether sessions play sound. They apply at once
and are remembered, as is the window's size.

| Keys | What they do |
| :--- | :--- |
| Ctrl+K | List every command |
| Ctrl+1, Ctrl+2, Ctrl+, | Computers, Share this computer, Settings |
| Ctrl+R | Look for computers again |
| Ctrl+=, Ctrl+-, Ctrl+0 | Larger, smaller, usual size |
| Ctrl+Q | Quit |

**While viewing, every key goes to the other computer**, those above too, except
these. While a menu of the window is open, the keys work the menu.

| Keys while viewing | What they do |
| :--- | :--- |
| Ctrl+Alt+Shift+Q | Disconnect, closing this tab |
| Ctrl+Alt+Shift+F | Switch full screen |
| Ctrl+Alt+Shift+T | A new tab: pick another computer |
| Ctrl+Alt+Shift+N, Ctrl+Alt+Shift+P | Next tab, previous tab |
| Ctrl+Alt+Shift+K | Type the saved password |

### Video

Viewer and host agree on the best video both can do, by themselves:

- **Hardware first on Linux, macOS and Windows.** Each connection tries
  H.265 on the GPU, H.264 on the GPU, H.265 on the CPU, then H.264 on the CPU.
  The viewer skips unavailable options and reconnects when changing codecs.
  A new connection starts from the top.
- Linux uses VA-API, macOS uses VideoToolbox and Windows uses Media Foundation
  with D3D11. Both software decoders are bundled. H.264 uses OpenH264 when installed.
  The Linux host checks GPU availability before accepting an H.265 request.
- **Bitrate and frame rate follow the network.** The host lowers the bitrate
  when the connection cannot carry it. When that leaves too few bits for a sharp
  picture at the full rate, the viewer asks for fewer pictures a second, down
  to a quarter of it, and goes back up when there is room again. The header
  then says so.
- **No waiting.** Each picture is encoded when it is captured and shown when it
  arrives. No encoder here looks ahead or sends pictures out of order.

The header shows what a session is using: `H.265 decoded on the GPU`, the size
and the megabits a second arriving.

- GPU encoding and decoding on Linux have only been tried on an Apple M5, with
  the v4l2-request VA-API driver. `goshview-host` uses a GPU's encoder only
  where the driver writes the stream's headers itself. When both GPU encoders
  are unavailable, the host uses software for the negotiated codec.
- The picture counts at which the frame rate is lowered are goshview's own
  choice, not measured against people's judgement.

### Tabs

Several computers can be open at once. The **+** in a session's header goes back
to the list to pick another, and each open one gets a tab. Keys and the pointer
go only to the computer on screen. One in a hidden tab is not heard and not
decoded, and its host is asked for 30 pictures a second instead of 60.

### Saved passwords

**Save password**, in a session's header, keeps a password for that computer: its
login, or anything it asks you for, a virtual machine's for example. From then
on **Type password** types it wherever the cursor is over there. Press Enter
yourself: goshview does not, so a password typed in the wrong place is not sent.
The arrow beside the button changes or forgets it.

- It is kept in your system's keyring, the Secret Service on Linux, one for each
  address. goshview's own files only note that there is one.
- It is typed as the key presses of a US keyboard, Shift included, so it works
  with TailRemote hosts too. On a computer with another layout, some characters
  come out differently.
- Anyone who can use your unlocked desktop can have goshview type it into a
  window that shows it.

This is not the [host password](#password) that a `goshview-host` asks for before
letting a viewer in. The viewer remembers that one by itself.

### Files

**Send files**, in a session's header, asks which files to send and puts them in
the other computer's Downloads folder. Dropping files or folders on the picture
sends them too, folders with everything in them. The header shows how far it has
got, and the same button stops it. A file that is already there is not replaced:
the new one is saved as `name (2)`.

The other way starts over there: copy files in the other computer's file
manager, then press **Get clipboard** here. They are saved in your Downloads
folder. Up to 16 files at once come this way, and no folders.

- So far this has only met `goshview-host`: fetching in a test desktop, by the
  button, and sending by the tests, which send to a running host without the
  window. It follows what TailRemote's viewer does, but has not yet been tried
  with a TailRemote host.
- Only one lot is on its way in a session at a time.
- Links inside a folder are not followed, and are left out.
- `goshview-host` takes files into Downloads or Desktop only, and offers the
  files on its clipboard only on sway and Hyprland, where it can read it.

### What has been tried


| The viewer with | Tried |
| :--- | :--- |
| TailRemote on Windows | Picture, mouse and keyboard, from a GNOME desktop; sound arrives |
| TailRemote on macOS | Picture and sound arrive; mouse and keyboard not yet |
| TailRemote on Linux | In a test desktop, direct network mode: picture, sound, mouse, keyboard |
| `goshview-host` | In a test desktop (sway): picture, sound, mouse, keyboard, clipboard, fetching files |

`goshview-host` shares sway and Hyprland desktops directly, and GNOME and KDE
Plasma through the desktop portals. **It has not yet run on a real GNOME or KDE
session**, and Hyprland support has only met a stand-in.

## Not there yet

- No browser viewer: web browsers, phones and tablets cannot connect to
  `goshview-host`.
- Host: no HDR. Files go to Downloads and Desktop only, and it does not tell
  viewers when files are copied. No clipboard on GNOME. Rotated displays arrive
  sideways.
- Viewer: shortcuts your desktop keeps for itself (Super, Alt+Tab) are not sent
  on. On macOS it has been built and opened, on Apple silicon, but not yet tried
  against another computer; it decodes video with VideoToolbox and has no sound
  yet. Native GPU playback on macOS and Windows still needs
  verification. Linux's GPU decoding has only been tried on an Apple M5.
  H.265 with a TailRemote host has not been tried yet.
- The window has not been tried with a screen reader, and on GNOME only in a
  headless mutter, not in a real desktop session since it was rebuilt.
- TailRemote's in-app updates and Omarchy theming.
- Waking and starting at login have only been tried against stand-ins: no
  sleeping computer has been woken, and no real login has started the host.

## Memory and CPU use

On a moving picture, goshview's viewer used **less than a third of the memory**
of TailRemote's browser viewer and **slightly more CPU**: both decode video on
the graphics hardware. On a still picture it used less than half the CPU. The
two hosts were close.

**Viewers**, both watching the TailRemote Linux host:

| | TailRemote in Chrome 159 | goshview |
| :--- | ---: | ---: |
| CPU, moving picture | 11% | 13% |
| CPU, still picture | 5% | 2% |
| Memory, moving picture | 507 MB | 149 MB |
| Memory, still picture | 489 MB | 154 MB |
| Graphics buffers, moving picture | 20 MB | 48 MB |
| Graphics buffers, still picture | 20 MB | 32 MB |

**Hosts**, both watched by the goshview viewer:

| | TailRemote (C) | goshview-host |
| :--- | ---: | ---: |
| CPU, moving picture | 56% | 50% |
| CPU, still picture | 1.0% | 0.6% |
| CPU, nobody connected | 0.0% | 0.0% |
| Memory, moving picture | 60 MB | 63 MB |
| Memory, still picture | 63 MB | 63 MB |
| Memory, nobody connected | 5 MB | 10 MB |

How this was measured, on 2026-12-29, before passwords, Wake-on-LAN, the window
for sharing and the move to GoshUI:

- A MacBook Air (M5) running Fedora 45. Each figure is the median of three
  30-second runs, except memory with nobody connected, the median of six.
- CPU is the share of one core. Memory is PSS, added up over every process of the
  program. Graphics buffers are counted by the graphics driver, separately.
- The shared screen was 1920×1080 in a headless sway, showing a 30 fps test
  pattern (moving) or one plain colour (still), with no sound playing on it.
- Both viewers had the same window size, sound on, and a 20 Mbps limit, which is
  goshview's default. TailRemote's page sets no limit by default. Left like
  that, it received 22 Mbps instead of 11, and on the moving picture Chrome's
  CPU use rose from 11% to 15% and the host's from 55% to 59%.
- Both ends ran on the one machine, so no real network was involved.

What these figures do not show:

- Chrome was started just for the test. If you already have it open, one more tab
  costs less memory than this.
- Without a VA-API driver goshview decodes on the CPU, which on this machine took
  56% on the moving picture.
- Both hosts encoded in software. TailRemote's can use video hardware on machines
  where it supports it. `goshview-host` could not when this was measured; it now
  encodes on the GPU through VA-API, which these figures do not include.
- TailRemote's macOS and Windows hosts were not measured.

### The window before and after GoshUI

The window sitting idle, before it was rebuilt on GoshUI-GPUI and after, on the
same machine. Averages; the figures vary from run to run and are rough.

| | Before | With GoshUI |
| :--- | ---: | ---: |
| Start until the window is up | 199 ms | 207 ms |
| Memory, drawing with the GPU | 92 MB | 84 MB |
| Memory, drawing in software | 180 MB | 186 MB |
| CPU, drawing with the GPU | 0.1% | 0.1% |
| CPU, drawing in software | 0.8% | 0.6% |
| Graphics buffers | 24 MB | 25 MB |
| Size of the `goshview` program | 25 MB | 39 MB |
| Clean release build of it | 2 min 15 s | 5 min 8 s |

Memory is where single runs differ most: 47 to 104 MB with the GPU, and 113 to
235 MB in software. The program is bigger and slower to build, mostly from the
fonts, icons and controls that come with GoshUI.

## Before you share a computer

- `goshview-host` **does not notice a locked screen**, so it does not turn
  viewers away then, as TailRemote does.
- Over Tailscale, anyone your tailnet's rules let reach port 7443 can control the
  computer. Nothing asks you to approve a connection. To ask them for a
  [password](#password), set one.
- Waking takes no password. Anyone your tailnet's rules let reach the host can
  ask it to send a wake packet to a network card they name.
- `--direct` mode is unencrypted HTTP, so anyone watching the network can take
  the token, and the password too if you set one. Use it only on a network you
  trust, with a password you use nowhere else.
- The viewer keeps the tokens and passwords of hosts it remembers unencrypted in
  `~/.config/goshview/viewer.json`, readable only by you.

## Build

The [public repository](https://github.com/goshitsarch-eng/goshview) uses
`main` for development. [GitHub Actions](https://github.com/goshitsarch-eng/goshview/actions/workflows/desktop.yml)
runs Linux and Windows builds for x64 and ARM64. See the
[build notes](docs/DEVELOPMENT.md#desktop-builds) for private dependency access
and package checks.

You need:

- Rust 1.101.0 (rustup picks it up from `rust-toolchain.toml`)
- **read access to
  [GoshUI-GPUI](https://github.com/goshitsarch-eng/GoshUI-GPUI)**, which is
  private. Cargo fetches its tag `v1.0.0`. Without access nothing in this
  repository builds, the host included, because Cargo resolves the whole
  workspace first.
- a C compiler and some headers. On Fedora 45, these were enough in a new
  container:

```sh
sudo dnf install git gcc gcc-c++ clang cmake pkgconf-pkg-config wayland-devel \
    libxkbcommon-devel libxkbcommon-x11-devel libxcb-devel openssl-devel \
    pipewire-devel fontconfig-devel freetype-devel alsa-lib-devel \
    vulkan-loader-devel openh264

# Let Cargo use git's credentials, for the private repository.
gh auth setup-git
CARGO_NET_GIT_FETCH_WITH_CLI=true cargo build --release
```

GoshUI-GPUI's licence grants nobody the right to redistribute it, so **do not
hand out a built `goshview`** until it has a licence compatible with the AGPL.

On Linux, `sh packaging/linux/install.sh` then installs both programs for your
user, in `~/.local/bin`, with the menu entry and icon.

On a Mac, with Rust and Xcode installed, `sh packaging/macos/bundle.sh` makes
`target/release/goshview.app`. The host inside it cannot share a Mac yet.

Running it needs:

- `libopenh264` (Fedora's `openh264`; the `noopenh264` stand-in does not work)
- PipeWire
- a Vulkan driver, for the viewer
- optionally libva and a VA-API driver, for the viewer to decode video on the
  GPU and the host to encode it there. Set `GOSHVIEW_SOFTWARE_DECODE=1`
  to skip both GPU decoders.
- Tailscale, for the machine list and for Tailscale mode

## Run

```sh
target/release/goshview                  # the window: connect, or share
target/release/goshview --list           # print the machines found
target/release/goshview ADDRESS          # connect straight to one

target/release/goshview-host             # share over Tailscale
target/release/goshview-host --direct    # share on the local network, with a token
```

In Tailscale mode the host runs `tailscale serve` to offer itself on port 7443,
which needs HTTPS certificates enabled for your tailnet.
`goshview-host --help` lists the other options.

### Sharing from the window or the command line

"Start sharing" in the window runs the host in the background, as the systemd
user service `goshview-host.service`. The same can be done in a terminal:

```sh
goshview-host start | stop | status
goshview-host direct on [--port N] | off | rotate-token | port N | status | token
goshview-host direct no-token | need-token
goshview-host password set | clear
goshview-host wake NAME|MAC [--broadcast ADDRESS]
goshview-host settings                    # open the window
```

The service runs the `goshview-host` that sits beside the program that started
it, so keep the two together. TailRemote's host uses the same ports: stop it
before sharing with goshview.

A sleeping computer is listed once goshview has seen it awake, running goshview
or TailRemote, and can be woken only if its firmware and network card allow
Wake-on-LAN.

### Password

A `goshview-host` can ask viewers for a password, on top of the tailnet or the
direct mode token. None is asked until you set one.

```sh
target/release/goshview-host password set     # typed twice, not shown
target/release/goshview-host password clear   # stop asking
```

The window has the same under "Share this computer".

A running host takes up the change within a second, and a new password drops
whoever is connected. The host keeps only an Argon2id hash of it.

The viewer asks for the password the first time and remembers it. It sends one
only to a host that asks, so it connects to TailRemote hosts as before. TailRemote
hosts cannot be given a password this way, and TailRemote's own viewers cannot
give one.

### By IP address, without Tailscale

With direct network mode on, a viewer on the same network connects with the
address the host shows, such as `http://192.168.1.5:7444/t/TOKEN`. To connect by
typing just `192.168.1.5`, turn on **Connect without a token** (Share this
computer, LAN / VPN), or run `goshview-host direct no-token`.

It is off until you turn it on. While it is on:

- **anyone on that network can see and control the computer** unless you set a
  [password](#password). Do not forward the port from your router;
- only private network addresses are let in, and only if they name the computer
  by IP address, `localhost` or a `.local` name, so that a web page elsewhere
  cannot reach it through your browser;
- they cannot change the sharing settings or unlock the screen;
- the traffic is not encrypted, as in all of direct mode.

This is for `goshview-host`. TailRemote hosts always need their token.

## Configuration

Everything is in `~/.config/goshview/`:

| File | What it holds |
| :--- | :--- |
| `viewer.json` | Hosts you have connected to, their tokens and passwords, and whether sessions play sound |
| `window.json` | The window's theme, density, scale, size and place |
| `settings.json` | The host's settings; change them with the window or `goshview-host` |

`viewer.json` from before the move to GoshUI is read as it is.

## Test

```sh
cargo test --workspace    # whatever needs no desktop
tools/test.sh             # everything, inside a private headless sway
```

`tools/test.sh` also needs sway, swaybg, WirePlumber, grim, wev,
xdg-desktop-portal, xdg-desktop-portal-wlr and gdbus. The tests of GPU decoding
skip where VA-API cannot decode, unless `GOSHVIEW_REQUIRE_VAAPI=1` is set, and
those of GPU encoding where it cannot encode, unless
`GOSHVIEW_REQUIRE_VAAPI_ENCODE=1` is. `GOSHVIEW_REQUIRE_H265=1` has
`tools/e2e.sh` insist that host and viewer settle on H.265 on the GPU.

`tools/hevc-conformance.sh` fetches the ITU's H.265 conformance streams (about
100 MB, into `target/`) and checks that the GPU decodes each to the checksum
that comes with it. On the Apple M5, 131 of the 136 eight-bit streams match;
the script's test names the five left out and why.

## Where things are

| Path | What it holds |
| :--- | :--- |
| `crates/goshview-viewer` | The window: viewing and sharing |
| `crates/goshview-client` | Finding and connecting to hosts |
| `crates/goshview-host` | The Linux host |
| `crates/goshview-server` | The host's signaling and access control |
| `crates/goshview-rtc` | WebRTC, ported from TailRTC |
| `crates/goshview-proto` | The messages between host and viewer |
| `crates/goshview-capture`, `-portal`, `-input` | Screen capture and input |
| `crates/goshview-audio`, `-codec`, `-opus`, `-media` | Sound and video |
| [`docs/rewrite/PLAN.md`](docs/rewrite/PLAN.md) | The plan and where it stands |
| [`docs/MODERNIZATION-REPORT.md`](docs/MODERNIZATION-REPORT.md) | The move to GoshUI: what changed, what was tested |
| [`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md), [`AGENTS.md`](AGENTS.md) | Working on the code |

`linux/`, `macos/`, `windows/`, `tailrtc/`, `shared/`, `web/`, `scripts/` and
`tests/` are TailRemote's original code, kept for reference until it is replaced.
Their documents, and `SKILL.md` and `CHANGELOG.md`, describe TailRemote rather
than goshview. Do not send reports about goshview to the addresses in them; see
[SECURITY.md](SECURITY.md).

## License

[AGPL-3.0](LICENSE), as TailRemote is. goshview is not affiliated with or
endorsed by Lewis Orton or Tailscale Inc. See also
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
