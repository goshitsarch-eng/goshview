# Third-Party Licenses

goshview and TailRemote are licensed under the **GNU Affero General Public
License v3.0 (AGPL-3.0)** (see [LICENSE](LICENSE)).

## The Rust programs (`crates/`)

| Component | Used by | License | Source |
|---|---|---|---|
| **GoshUI-GPUI** 1.0.0 | Window | **Private; no public license** (see below) | `goshitsarch-eng/GoshUI-GPUI` |
| **Carbon Design System** colors, type and icons, through GoshUI-GPUI | Window | Apache-2.0, Copyright IBM Corp. | https://github.com/carbon-design-system/carbon |
| **IBM Plex** fonts, built into the window through GoshUI-GPUI | Window | SIL OFL 1.1, Copyright IBM Corp., Reserved Font Name "Plex" | https://github.com/IBM/plex |
| **GPUI** 0.3 | Window | Apache-2.0 | https://github.com/zed-industries/zed |
| **GPUI Kit** 1.1.0 | Window | Apache-2.0 | https://crates.io/crates/gpui-kit |
| **OpenH264**, loaded from the system when run, not built in | Window, host | BSD-2-Clause | https://github.com/cisco/openh264 |

The other Rust dependencies are under permissive licences or MPL-2.0.
`cargo deny check licenses` lists and checks them against [deny.toml](deny.toml).

**GoshUI-GPUI is not open source.** Its licence grants no public permission to
use or redistribute it, so a build of the `goshview` window must not be handed
out to others until it has a licence compatible with the AGPL. `goshview-host`
does not use it. No GoshUI-GPUI source is part of this repository.

## TailRemote's original code

TailRemote links against the following third-party open-source library:

| Component | Platform | License | Source |
|---|---|---|---|
| **Mbed TLS** | macOS, Windows | Apache-2.0 OR GPL-2.0-or-later | https://github.com/Mbed-TLS/mbedtls |

### Optional Runtime Downloads (Not Bundled)

- **Virtual Display Driver** (Windows, MIT, https://github.com/VirtualDrivers/Virtual-Display-Driver): optionally downloaded and installed on demand when the user enables virtual displays.

---

### Opus / RFC 6716 BSD-3-Clause License Notice

`shared/TailOpus.c`, and its Rust port in `crates/goshview-opus`, incorporate CELT reference tables and range-coding / bit-allocation algorithms derived from Opus / RFC 6716:

```text
Copyright 2001-2011 Xiph.Org, Skype Limited, Octasic,
                    Jean-Marc Valin, Timothy B. Terriberry,
                    CSIRO, Gregory Maxwell, Mark Borgerding,
                    Erik de Castro Lopo

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions
are met:

- Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.

- Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.

- Neither the name of Internet Society, IETF or IETF Trust, nor the
names of specific contributors, may be used to endorse or promote
products derived from this software without specific prior written
permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```
