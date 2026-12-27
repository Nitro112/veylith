# Third-party notices

Veylith itself is licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` and `LICENSE-APACHE`).
This file lists the third-party code and software it builds on.

## Compiled into Veylith

### Opus (audio codec) — BSD 3-Clause
Built from source and linked into `veylith-host.exe` and the PC client (via the `opus-head-sys`
crate, MIT OR Apache-2.0). Upstream: <https://github.com/xiph/opus>. Opus is covered by
royalty-free patent licenses, listed at <https://opus-codec.org/license/>.

```
Copyright 2001-2023 Xiph.Org, Skype Limited, Octasic,
                    Jean-Marc Valin, Timothy B. Terriberry,
                    CSIRO, Gregory Maxwell, Mark Borgerding,
                    Erik de Castro Lopo, Mozilla, Amazon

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

Opus is subject to the royalty-free patent licenses which are
specified at:

Xiph.Org Foundation:
https://datatracker.ietf.org/ipr/1524/

Microsoft Corporation:
https://datatracker.ietf.org/ipr/1914/

Broadcom Corporation:
https://datatracker.ietf.org/ipr/1526/
```

### AMD AMF headers — MIT
`crates/encoder/src/amf/ffi.rs` transcribes interface definitions from the AMF SDK headers
(<https://github.com/GPUOpen-LibrariesAndSDKs/AMF>, `amf/public/include`). The AMF runtime itself
(`amfrt64.dll`) is part of the AMD graphics driver and is not shipped with Veylith.

```
Copyright (c) 2016 Advanced Micro Devices, Inc. All rights reserved.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
```

### parsec-vdd (driver control interface) — MIT
`crates/display/src/parsec.rs` follows the IOCTL interface documented in
<https://github.com/nomi-san/parsec-vdd> (`core/parsec-vdd.h`), Copyright (c) 2023 Nguyen Duy, MIT License.

### Rust crates
All Rust dependencies (see `Cargo.lock`) are under permissive licenses: MIT, Apache-2.0, BSD-3-Clause,
ISC, Zlib, Unicode-3.0, CC0/MIT-0 or Unlicense, mostly dual-licensed MIT OR Apache-2.0. Two crates
used by the PC client's web view (`cssparser`, `selectors`, via `wry`) are MPL-2.0 and used unmodified;
their source is available on crates.io. To list every crate with its license:

```
cargo metadata --format-version 1 | jq -r '.packages[] | "\(.name) \(.version): \(.license)"'
```

### Android app
The Android app uses only the Android SDK and Kotlin standard library (Apache-2.0). JUnit
(EPL-1.0) is used for tests only and is not part of the app.

## Installed separately (not redistributed by Veylith)

The Windows installer can download and run these drivers' own installers from their official
releases. They keep their own licenses and are not part of Veylith:

- **Parsec Virtual Display Driver** (virtual monitor), from <https://github.com/nomi-san/parsec-vdd>
  releases. The driver is made by Parsec Cloud, Inc.
- **ViGEmBus** (virtual game controllers), BSD 3-Clause, Copyright (c) Nefarius Software Solutions e.U.,
  from <https://github.com/nefarius/ViGEmBus> releases.
- **Microsoft Edge WebView2 Runtime** (PC client UI), part of Windows 11.

## Video codecs
H.264 and HEVC video is encoded by the GPU's own hardware encoder (AMD AMF, or the GPU driver's
Media Foundation encoder) and decoded by the device's hardware decoder. Veylith contains no
H.264/HEVC codec implementation of its own.
