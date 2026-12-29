# Moving the goshview window to GoshUI-GPUI

2026-12-29. What was done, what was checked, and what was not.

## Summary

The window of `goshview` (viewing and sharing) was rebuilt on GoshUI-GPUI 1.0.0.
It has a side navigation with three pages, Carbon light and dark themes, a
command palette, confirmations for what cannot be undone, and its own title bar.
What the old window did, it still does. The host, the protocol and the saved
hosts file are unchanged.

Not finished, and so not to be taken as done:

- **Builds of the window cannot be handed out.** GoshUI-GPUI is private and its
  licence grants no right to redistribute it, while goshview is public and under
  the AGPL. This needs a licence decision.
- **CI fails until a secret is added** (`GOSHUI_TOKEN`), so it has checked
  nothing yet.
- Built and run on Linux aarch64 only. Not tried with a screen reader, and not
  in a real GNOME or KDE session.

## Before and after

**Before** (commit `aa05391`): one scrolling screen drawn directly with GPUI
0.3. Buttons, text fields, checkboxes and tabs were written by hand (`ui.rs`,
`text.rs`), with one fixed dark palette.

**After:** `goshview-viewer` is a library and a thin program.

```
main.rs ── arguments, --list
lib.rs  ── opens the window
  app.rs          navigation, commands, connecting, preferences
  computers.rs    settings.rs    share.rs      the pages
  session.rs      header, picture, pointer, keys
  system.rs       trait System: network, Tailscale, systemd, host
  connect.rs  video.rs  sound.rs  input.rs  keyboard.rs
```

Architectural changes:

- Everything outside the window goes through one trait, `System`. The real one,
  the tests' stand-in and the `demo` example implement it.
- Those calls run off the UI thread.
- Window preferences are kept by GoshUI's `Store` and `Autosave` in
  `window.json`, apart from the host's `settings.json`.
- The hand-made widgets are gone.

## Versions

| | |
| :--- | :--- |
| Rust | 1.101.0, edition 2024 (latest stable on the day) |
| GoshUI-GPUI | 1.0.0, tag `v1.0.0`, commit `30594946` |
| GPUI Kit | 1.1.0 (what GoshUI 1.0.0 requires) |
| GPUI | 0.3.0 |

`gpui-base`, `gpui-component`, its macros and `gpui-kit-assets` are held at
1.1.0 in `Cargo.lock`, as in GoshUI's own, although 1.2.0 exists. Otherwise the
lock file was at the newest compatible versions but for one patch release of
`bitflags`.

## Documentation used

- Context7, library `/goshitsarch-eng/goshui-gpui`: installation and versions,
  application setup, theming, text input, commands, accessibility, pitfalls,
  platforms.
- The documentation, API signatures, tests and sources of the `v1.0.0` checkout,
  for components and testing. Signatures were checked there before use.

No GoshUI source or documentation was copied into this repository, and GoshUI
was not changed.

## Feature parity

| What the old window did | Now |
| :--- | :--- |
| List machines sharing on the tailnet; refresh | Same, with platform, state and latency |
| Connect by pressing one | Same; also a right-click menu |
| Copy a machine's link | Same, with a "Link copied" message |
| Offline machines, when last seen, Wake | Same |
| Connect by address and token | Same page, a labelled form |
| Recent hosts | Same |
| Cancel while connecting | Same |
| Ask for, remember and forget a password | Same, as a dialog |
| `goshview ADDRESS`, `--list`, `--help`, `--version` | Same |
| Session: displays, sound, send and get clipboard, full screen, disconnect | Same, in the header; icons or a menu when narrow |
| Session status and messages | Same |
| Ctrl+Alt+Shift+Q and F | Same |
| Start and stop sharing, start at login | Same page of its own |
| Tailscale and LAN / VPN tabs, address, QR code | Same |
| Port, further addresses, new token | Same; a new token **now asks first** |
| Set, change and remove the password | Same, as dialogs; removing **now asks first** |
| Copy a prompt for an AI assistant | Same |
| Messages for a failing host, another host on the port, direct mode | Same |

New: side navigation, a Settings page (theme, contrast, density, scale, motion,
sound), command palette and shortcuts, remembered window size, about dialog,
status bar showing whether this computer is shared.

Deliberate differences: the two confirmations; the window follows the system's
light or dark setting where it was always dark.

## Design

GoshUI's controls and Carbon's colour roles, type and spacing throughout. One
list per subject instead of stacked boxes; two columns where there is room, so
that each page fits a 1280×800 screen except the longer LAN / VPN tab, which
scrolls; one primary button per page or dialog.

## Performance

The window idle, old against new, on the same machine (MacBook Air M5, Fedora 45), release builds, averages. These are rough: single runs differ widely.

| | Before | After |
| :--- | ---: | ---: |
| Start until the window is up (6 starts) | 199 ms | 207 ms |
| Memory (PSS), GPU, headless mutter (3 runs) | 92 MB | 84 MB |
| Memory (PSS), software, headless sway (3 runs) | 180 MB | 186 MB |
| CPU, GPU | 0.1% | 0.1% |
| CPU, software | 0.8% | 0.6% |
| Graphics buffers | 24 MB | 25 MB |
| `goshview` program | 25.3 MB | 39.5 MB |
| Clean release build | 135 s | 308 s |
| Crates in the normal dependency tree | 507 | 595 |

The new memory figures ranged from 47 to 104 MB with the GPU and 113 to 235 MB
in software; the old ones hardly varied. The program and the build are clearly
bigger.

**Not measured for the new window:** memory and CPU during a session, resizing,
long-running leaks. The comparison with TailRemote in the README was taken with
the old window.

## Tests

| Check | Result |
| :--- | :--- |
| `cargo fmt --all --check` | pass |
| `cargo check --workspace --all-targets --locked` | pass |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | pass |
| `cargo test --workspace --locked` | pass |
| `cargo build --workspace --release --locked` | pass, no warnings |
| `cargo deny --all-features check` | advisories, bans, licences, sources ok |
| `tools/test.sh` (compositor tests and end to end) | pass, but see below |

The old window's crate had 7 tests of its helpers. It now has 28, 18 of which
click and type in the window: navigation, theme saved, zoom, connecting,
passwords, tokens, keys of a session, menus, sharing confirmations, waking,
keyboard-only use, and that every button has a name and fits at 360×320 and at
200%.

The end to end test (`tools/e2e.sh`) now also sends Tab, Enter and Ctrl+Q in a
session, checks the host got them and the viewer stayed, and leaves with the
chord. It was seen to fail with the key interception switched off.

Six ignored tests were not run: two codec benchmarks, three against the C host
and one that writes files. None of that code changed.

On the final code the end to end step failed once, having heard no sound from
the host while the machine was heavily loaded, and passed the next three runs.
The cause was not found.

There are no automated picture comparisons: GPUI cannot capture on Linux.

## Accessibility

Checked by test: every button on each page and in the session header has a name;
nothing is cut at 360×320 at 100% or 200%; a machine can be reached with Tab and
connected to with Enter; Escape closes dialogs and menus. Looked at in
screenshots: focus outline, 200% with high contrast. Page titles were given the
heading role, which no test checks.

**Not checked:** a screen reader, by script or by a person; the Tab order of
every page; measured contrast (it relies on Carbon's roles).

## Platforms

| Platform | State |
| :--- | :--- |
| Linux aarch64, headless sway | Built, tested, run, end to end with a host |
| Linux aarch64, headless GNOME compositor (mutter) | Built, run, looked at; not operated |
| Linux aarch64, real GNOME or KDE session | Not tried since the rebuild |
| Fresh Fedora 45 container, CI's packages | See [the clean build](#clean-build) |
| Linux x86_64 | Not built |
| Windows, macOS | Not built |

Window sizes looked at: 360×320, 400×720, 720×640, 1100×700, 1280×800,
1920×1080, and 1280×800 at 2× output scale.

### Clean build

In a new `fedora:45` container with only the CI workflow's packages: formatting,
lint, the 574 tests of the workspace and the release build passed. Cargo's
downloads came from this machine's cache, so fetching GoshUI-GPUI with a token
has not been tried, nor `cargo deny` there; that container was aarch64 where
CI's is x86_64; and it ran before the last two small changes (a heading role and
one test).

## Screenshots

In `docs/screenshots/`, from the running window: `main`, `sharing`, `settings`,
`password` (1280×800, the `demo` example's invented computers) and `session`
(1280×760, a throwaway host showing two terminals), each `-light` and `-dark`.

## Defects found and fixed

| Defect | From | Regression check |
| :--- | :--- | :--- |
| The saved token of the last host was sent to another one, after retyping the address or with `goshview URL` | Old window | Two tests |
| With a header menu open in a session, its keys went to the other computer | Rebuild | Test |
| On GNOME, a display's name was cut, and at 360 px the host's name was squeezed out | Rebuild | Test of the room rule; `demo` under mutter |
| Session controls ran off the right edge at 1000 px | Rebuild | Test over widths |
| The address field had no focus at start or after leaving | Rebuild | Test |
| A theme's label was cut ("As the system") | Rebuild | Renamed |
| The address column stayed narrow in a narrow window | Rebuild | Looked at |
| No title bar on GNOME | Old window | Looked at under mutter |

Found, not ours to fix: GPUI 0.3 panics when a window is started in headless
sway after a virtual keyboard has come and gone (the old program does the same).

## Remaining limitations

- GoshUI-GPUI's licence, above. Third-party notices are in
  [THIRD_PARTY_LICENSES.md](../THIRD_PARTY_LICENSES.md).
- Needs access to a private repository to build anything in the workspace.
- TailRemote's three CI workflows remain; they only watch its C, C++ and Swift.
- The limitations of the program itself are unchanged: see the
  [README](../README.md#not-there-yet).

## Delivery

Pushed to `main` of <https://github.com/goshitsarch-eng/goshview> on top of
`aa05391`, without force, and the `rust-gpui-rewrite` branch with it:

| Commit | |
| :--- | :--- |
| `427a84e` | Mark the crates as not for crates.io |
| `111a27b` | Rebuild the window on GoshUI-GPUI |
| `a4fce2b` | Check the Rust programs in CI |
| `aff875f` | Use the current checkout action |

This report and the other documentation follow in the next commit.

The Rust workflow ran on GitHub for `a4fce2b` and `aff875f`. Both runs set up
the Fedora container, installed the packages and checked out the code, then
stopped, as written, because `GOSHUI_TOKEN` is not set. No formatting, lint,
test or build step has run there. The repository had no branch rule or pull
request requirement in the way of the push.
