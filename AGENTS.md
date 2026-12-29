# Instructions for coding agents

goshview is the Rust code in `crates/`. `linux/`, `macos/`, `windows/`,
`tailrtc/`, `shared/`, `web/`, `scripts/`, `tests/` and `SKILL.md` belong to
TailRemote, the program it was forked from, and are kept for reference.

## Before you change the interface

The window (`crates/goshview-viewer`) is built with **GoshUI-GPUI 1.0.0** (tag
`v1.0.0`, commit `30594946`), on gpui-kit 1.1.0 and GPUI 0.3.0.

**Consult Context7 for GoshUI-GPUI documentation before you modify the
interface.** Resolve the library `/goshitsarch-eng/goshui-gpui`, then ask about
what you are going to use: components, state and events, themes and spacing,
accessibility, testing. Do not guess an API; check it against the installed
version under `~/.cargo/git/checkouts/goshui-gpui-*/`, which also holds its
documentation and a list of every signature.

GoshUI-GPUI is private and has no public licence. Do not copy its source or
documentation into this repository, do not change it as part of work here, and do
not upgrade GPUI or GPUI Kit apart from it.

## Rules of the interface

- Use GoshUI's controls. Take colors from the Carbon roles (`cx.carbon()`),
  sizes from `theme::scaled` and type from GoshUI's styles. The only fixed colors
  are the black behind the picture and the black and white of a QR code.
- Whatever leaves the window (the network, Tailscale, systemd, the host) goes
  through the `System` trait in `system.rs`, off the UI thread, so that tests and
  the demo can stand in.
- While a session is on screen every key belongs to the host. Anything of the
  window's own that takes keys has to be known to `keys_are_the_windows` in
  `session.rs`, or what is typed into it goes to the other computer.
- On GNOME the window draws its minimize, maximize and close buttons in its
  header. Tests do not draw them; look at narrow widths under mutter.
- A change to what the window does comes with a test in `tests.rs`.

## Testing without harm

- Capture, input and sound tests run only inside `tools/headless.sh`. Never point
  them at the desktop, the sound server or `/dev/uinput` of the person working.
- Do not change the real Tailscale configuration or start units in the real
  systemd user session.
- No real tailnet, machine names or addresses in anything committed. Use
  `example.ts.net` and `192.0.2.x`.

## Before you call it done

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo deny --all-features check
tools/test.sh
```

See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) for how, and
[docs/rewrite/PLAN.md](docs/rewrite/PLAN.md) for where the work stands.
