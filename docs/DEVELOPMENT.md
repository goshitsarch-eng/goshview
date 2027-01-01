# Working on goshview

The rules for changing the interface are in [AGENTS.md](../AGENTS.md). What to
install and how to get at GoshUI-GPUI is in the [README](../README.md#build).

## How the window is put together

`crates/goshview-viewer` is a library (the window) and a small program
(`main.rs`) that runs it against this computer.

| File | What is in it |
| :--- | :--- |
| `app.rs` | The window: navigation, commands, connecting, settings kept |
| `computers.rs`, `share.rs`, `settings.rs` | The three pages |
| `session.rs` | Viewing a computer: header, picture, pointer and keys |
| `system.rs` | Everything outside the window, behind one trait |
| `connect.rs`, `video.rs`, `sound.rs`, `input.rs`, `keyboard.rs` | The session's workings |
| `preferences.rs`, `config.rs` | `window.json` and `viewer.json` |

## Looking at it without a network

```sh
cargo run -p goshview-viewer --example demo -- --dir /tmp/goshview-demo
```

The computers are invented and nothing on this one is asked or changed.
`reading-room` asks for a password, `media-shelf` starts a session that never
gets a picture, and the rest refuse. The screenshots in `docs/screenshots/` of
everything but a session come from it.

## Tests

`cargo test --workspace` covers the window with GPUI's test platform: clicks and
keys against a stand-in `System`, with no compositor. `tools/test.sh` adds the
tests that need a compositor and the end to end test.

What the test platform cannot show, look at:

- **Headless sway** (`tools/headless.sh`, capture with `grim`). A window started
  after a virtual keyboard has come and gone in that session panics inside
  GPUI 0.3, so start the window first.
- **Headless mutter** (`mutter --headless --virtual-monitor 1920x1080`), for
  GNOME: it is where the window draws its own title bar buttons. Give it a
  D-Bus session, PipeWire and runtime directory of its own.

## Dependencies

`deny.toml` lists the licences and sources allowed.

## Desktop builds

Use **Actions → Goshview desktop → Run workflow** on `main`. Changes to the
Rust workspace, packaging, toolchain and workflow also start a build. Four
standard GitHub-hosted runners build Linux and Windows for x64 and ARM64.
Choose one runner for a targeted retry, or all four for the full build.
An updated commit cancels the previous run with the same scope. A failed job leaves the other
architectures running. No pull request can start the private dependency step.

The `desktop-main` environment allows only the `main` branch. Configure one
read-only credential for `goshitsarch-eng/GoshUI-GPUI` there, either
`GOSHUI_TOKEN` with Contents read access to that repository alone or
`GOSHUI_READ_KEY` with its dedicated read-only deploy key. The workflow
checks the tag against the commit in Cargo.lock before starting the matrix.
Only the fetch steps receive the credential. Builds and tests run offline.

Linux packages include a portable archive, DEB, RPM, Flatpak and Cpak.
On Ubuntu 24.04, run `bash packaging/cpak/ci.sh` after compiling both release
executables. It needs Podman, Python 3.11+, curl, binutils and current apt
indexes for the native architecture. It verifies the Cpak CLI and storage helper against
pinned SHA-256 checksums, builds a local OCI image with Ubuntu libraries and tests the
extracted archive. See [Cpak usage](../packaging/cpak/README.md). Windows
builds a portable ZIP and a per-user Inno Setup installer. The Windows ARM64
job runs software HEVC fixtures separately because the external OpenH264 test
DLL is x64 only.

Windows ARM64 also needs a COFF-compatible path in nanocodec-dsp 0.18.0.
After fetching the locked dependencies, run
`python packaging/ci/windows-arm64.py` and pass
`--config target/ci/windows-arm64/cargo.toml` immediately after `cargo`
for tests and release builds. This verifies the crate archive, extracts a
temporary copy and selects the crate’s Rust NEON AV1 transform table on
Windows. Its bundled assembly supports only ELF and Mach-O. Recheck this
workaround on the next dependency update.

Release profiles use thin LTO and eight code generation
units to reduce peak memory. The jobs record checksums. Normal pushes discard packages when jobs finish.
For a private build on Linux, use GitHub CLI with workflow dispatch access,
OpenSSL 3+, Python 3.12+ and a new destination directory.

```sh
bash packaging/ci/deliver.sh "$HOME/Desktop/Goshview-$(date +%Y%m%d-%H%M%S)"
```

Leave this running until the downloads finish. The helper creates a temporary
in-memory key and sends only its public certificate to the workflow.
Each runner uploads one encrypted archive with one-day retention. The helper
downloads, decrypts and verifies package checksums, then removes the temporary
key on exit. An interrupted delivery requires a fresh build. Keep the output
private. The helper creates no release.

For a tagged build, match the run SHA to the version tag, prepare a draft on
that tag, then attach the verified packages, checksums and notices from a
trusted maintainer machine. Keep the build jobs read-only. Confirm permission
to distribute the compiled viewer and meet source obligations before publishing.

---

# TailRemote's development guide

This document covers building TailRemote from source, signing/notarizing macOS releases, and running end-to-end tests.

---

## Build from Source

### macOS
Requires Xcode Command Line Tools (Swift 5.10+) on Apple Silicon (macOS 13.0+):

```sh
./macos/install.sh
open ~/Applications/TailRemote.app
```

This builds `TailRemote.app`, installs it to `~/Applications/TailRemote.app`, and symlinks the CLI to `/opt/homebrew/bin/tailremote`.

Settings are persisted in `~/Library/Application Support/TailRemote/settings.json`.

### Windows
Requires CMake 3.24+ and Visual Studio 2022 Build Tools. See [windows/README.md](../windows/README.md) for full Windows setup and build instructions:

```powershell
.\windows\build.ps1 -Architecture x64
```

### Omarchy / Arch Linux
Requires CMake, Ninja, GCC, `wayland`, `wayland-protocols`, `libpipewire`, `wl-clipboard`, and `curl`:

```sh
./tailrtc/scripts/build_mbedtls_min.sh
cmake -S linux -B linux/build -G Ninja -DCMAKE_BUILD_TYPE=Release
cmake --build linux/build
ctest --test-dir linux/build --output-on-failure
```

### Slim WebRTC Source Build (macOS Benchmark / Receiver Harness Only)
Production macOS, Windows, and Linux builds use the in-tree C `tailrtc/` engine. If you want to run the macOS head-to-head `MediaTransport` benchmark against libwebrtc M158 as a reference receiver:

```sh
# macOS: build slim WebRTC.xcframework for the reference receiver / benchmark harness
./scripts/webrtc/build-macos.sh
TAILREMOTE_WEBRTC_LOCAL_PATH=/path/to/WebRTC.xcframework swift test --package-path macos
```

---

## Packaging & Notarization (macOS Release)

To build a signed `.dmg` and `.zip` for distribution (requires a `Developer ID Application` certificate):

```sh
# One-time setup for Apple notarization credentials
xcrun notarytool store-credentials tailremote \
  --apple-id <your-apple-id> \
  --team-id <YOUR_TEAM_ID> \
  --password <app-specific-password>

# Build, sign with hardened runtime, notarize, and staple
NOTARY_PROFILE=tailremote ./macos/release.sh
```

Output artifacts are written to `macos/dist/`.

---

## End-to-End Tests

With a virtual display active on macOS, run the visual input fixture on the host:

```sh
swift tests/e2e/input-fixture.swift
```

On the viewer machine (Chrome + Node.js 22+):

```sh
HEADED=1 node tests/e2e/viewer.mjs "$HOST_URL/display/virtual" --fixture
```
