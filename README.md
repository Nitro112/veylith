<p align="center"><img src="assets/logo/veylith-wordmark.svg" alt="Veylith" height="72"></p>

<h3 align="center">Your PC. Your console.</h3>
<p align="center">Turn your gaming PC into a console. Play on your TV without boundaries.</p>
<p align="center">
  <a href="https://discord.gg/muWHkwHymq"><img src="https://img.shields.io/badge/Discord-Join%20us-5865F2?style=for-the-badge&logo=discord&logoColor=white" alt="Join us on Discord"></a>
  <a href="../../releases/latest"><img src="https://img.shields.io/badge/Download-latest-FF5B57?style=for-the-badge&logo=github&logoColor=white" alt="Download the latest release"></a>
</p>

> [!IMPORTANT]
> **Android testers wanted!** We're getting the Android TV and phone app ready for the Google Play
> Store and need people to test it on their own TVs and phones first. If you have an Android TV,
> Google TV or Android phone and a Windows gaming PC, please join us on
> **[Discord](https://discord.gg/muWHkwHymq)** and apply in #tester-applications.
>
> **NVIDIA owners too:** NVIDIA GPUs have basic support (see [Requirements](#requirements)). Testers
> with NVIDIA cards help us build a better, faster NVIDIA encoder.

# Veylith

**Your gaming PC becomes a console for the TV.** Games run on an invisible
virtual display, get encoded on the GPU, and stream over your home network to
an Android TV or phone. Your monitors stay dark (or off), and nothing goes
through the cloud.

![Veylith on the PC, the TV and a phone](docs/images/hero.jpg)

## Highlights

- **Headless by design.** Each game gets its own virtual display that never
  appears on your monitors. No HDMI dummy plug, no mirroring, and it works with
  the monitors switched off.
- **Fast.** Frames stay on the GPU from capture to encode (H.264 or HEVC,
  ultra-low-latency mode): on AMD 2.7–4.4 ms to encode a 1080p–1440p frame,
  60 fps. Packets are paced so even a TV with a 100 Mbit/s port gets a clean
  stream.
- **Holds up on Wi-Fi.** Error correction lets the TV rebuild lost packets instead of freezing for a
  keyframe (at 3 % packet loss: 36 → 59 fps on our test TV). Game sound can be Opus-compressed
  (~0.13 instead of ~1.5 Mbit/s) for weak connections.
- **Low delay on ordinary TVs, not just gaming screens.** Many TVs send app
  video through their own picture-processing chain, which adds a lot of delay.
  Veylith can draw the picture as app graphics instead and skip that chain. On
  our test TV this cut the TV-side delay from about 75 ms to about 42 ms at a
  full 60 fps. [More below](#low-delay-on-tvs-that-arent-made-for-gaming).
- **A console-style TV app.** Your library with cover art and backgrounds,
  one-button launch, an in-game menu (Resume, Stop game, Leave stream, Smooth
  motion, Stats), and controller support (Xbox and other Bluetooth pads). Phones
  run the same app.
- **Your games, found for you.** Installed Steam games show up automatically;
  add any other game (or launcher script) in the PC dashboard.
- **Native PC dashboard.** See what's playing with live stats, manage the
  library and paired devices, and tune codec, bitrate cap and pacing. A real
  window in the system tray, with no browser and no open web port. It can
  start with Windows.
- **Game audio only.** Only the game's own sound is captured, not your
  notifications or music.
- **Secure from the first connection.** TVs pair with a 6-digit PIN shown on
  the PC. Control runs over TLS 1.3 with pinned keys, and video, audio and input
  are encrypted with AES-GCM. Nothing is exposed to the internet, and nothing
  can run commands on the PC except launching games from its own library.
- **Connection test.** One button on the TV measures the link and suggests the
  best bitrate and resolution.
- **Smooth motion, if you want it.** Opt in per game to even out frame timing
  at the cost of a few milliseconds.
- **Works over a VPN.** For example Tailscale, to play on your phone away from
  the TV.

## Screenshots

| TV: library | TV: launching a game |
|---|---|
| ![Library on the TV](docs/images/tv-library.jpg) | ![Launch screen](docs/images/tv-launch.jpg) |
| **TV: finding the PC** | **TV: pairing with a PIN** |
| ![PC list on the TV](docs/images/tv-connect.jpg) | ![PIN pairing](docs/images/tv-pairing.jpg) |
| **TV: settings and connection test** | **Phone: library** |
| ![Settings with connection test](docs/images/tv-settings.jpg) | ![Library on a phone](docs/images/phone-library.jpg) |

| PC dashboard: home | PC dashboard: library |
|---|---|
| ![Dashboard home](docs/images/dashboard-home.png) | ![Dashboard library](docs/images/dashboard-library.png) |
| **PC dashboard: devices** | **PC dashboard: settings** |
| ![Dashboard devices](docs/images/dashboard-devices.png) | ![Dashboard settings](docs/images/dashboard-settings.png) |

<sub>Screenshots use a demo PC and fictional games with generated artwork.</sub>

## Low delay on TVs that aren't made for gaming

Streaming apps usually hand the decoded picture to the TV's **video plane**: the
hardware path the TV uses for films. On many TVs that path runs the picture through
the TV's own processing (scaling, noise reduction, motion and colour "enhancement")
before it reaches the panel, and that can add more delay than the whole stream from the
PC. A TV's *Game* picture mode turns much of that off, but cheaper and older TVs often
don't have one, or it doesn't cover apps.

Veylith can skip the video plane completely. In **Graphics 60 fps** output the TV app
takes each decoded frame, uploads it to the GPU and draws it with OpenGL, like a game's own
graphics. The picture never enters the film path, so the TV has nothing to process.

Measured on our test TV (a Philips Android TV with a MediaTek chip), streaming the
1080p60 test pattern, with Settings → **Find best video output**:

| Video output | Shown on screen | TV-side delay |
|---|---|---|
| Direct (TV video plane) | 60 fps | about 75 ms |
| Graphics | 48 fps | about 35 ms |
| **Graphics 60 fps** | **60 fps** | **about 42 ms** |

That's about **33 ms less** at a full 60 fps, and it feels clearly more responsive in
games. Plain *Graphics* is a little faster still, but on this TV it only reaches about
48 fps.

![Find best video output on the TV](docs/images/tv-video-output.jpg)

**Will it help on your screen?** It depends on the TV, so Veylith doesn't assume:

- We have measured this on one TV so far, the MediaTek-based Philips above. TVs that
  process video heavily should gain the most. A screen whose video path adds almost
  nothing, such as a monitor or a phone, gains little.
- **Find best video output** streams the test pattern through each output on *your*
  screen, measures the frame rate and the delay, and keeps the fastest one that holds
  about 60 fps. With Video output set to **Automatic**, the app then uses that result.
  Before you run the test, Automatic picks Graphics 60 fps on MediaTek TVs and Direct
  everywhere else.
- The delays are the app's own estimates from the decoder and the display timing. They
  weren't measured with a camera, and they don't include the panel itself. The TV's
  picture mode still sets colour and brightness in every output, so *Game* mode is
  still worth turning on if your TV has it.

## How it works

```
 Windows PC                                              Android TV / phone
┌─────────────────────────────────────────────┐         ┌─────────────────────────┐
│ game ─▶ virtual display (Parsec VDD)        │  TLS    │ library, pairing, menus │
│          │                                  │◀──────▶ │                         │
│          ▼ Desktop Duplication (GPU)        │ control │                         │
│        GPU encoder (H.264 / HEVC)       ────┼─────────▶ MediaCodec ─▶ screen    │
│ game audio (per-process loopback)  ─────────┼─ AES ──▶ AudioTrack               │
│ virtual Xbox pad (ViGEmBus)  ◀──────────────┼─ GCM ─── controller               │
└─────────────────────────────────────────────┘   UDP   └─────────────────────────┘
```

The encoder is AMD AMF on Radeon GPUs, and the GPU driver's own Media Foundation hardware encoder on
NVIDIA and Intel. Wire formats are in [PROTOCOL.md](PROTOCOL.md).

## Download

Get the latest files from the [Releases](../../releases) page:

- **Veylith-Setup-x.y.z.exe** is a setup wizard that installs the PC host for your Windows user (no
  administrator rights): choose whether Veylith starts with Windows and whether to add a desktop shortcut,
  and launch it at the end. If a driver below is missing or outdated, the wizard offers to install it:
  it downloads the official installer, checks its fingerprint and runs it (that installer asks for
  administrator permission itself). Running a newer setup updates Veylith in place and keeps your pairings
  and settings. Remove it under *Settings → Apps → Installed apps*.
- **Veylith-PC-Client-x.y.z.exe** plays on another Windows PC (a laptop, say): run it and choose to install it.
- **Veylith-Android-x.y.z.apk** is the app for Android TV, Google TV and phones (one app for all; install steps below).

The files are not code-signed yet: Windows SmartScreen may warn (*More info → Run anyway*),
and Android asks you to allow installing apps from this source.

## Requirements

**PC (host)**
- Windows 10 2004 or later, or Windows 11.
- **A GPU with a hardware video encoder:**
  - **AMD Radeon:** fully supported and tuned (AMF). This is what Veylith is developed and tested on.
  - **NVIDIA GeForce / Intel:** basic support through the driver's Media Foundation encoder. It
    works the same way, but adds a few milliseconds of encode time, and we haven't been able to
    test it on NVIDIA or Intel hardware ourselves yet. **We need NVIDIA testers** to build a native
    NVENC encoder with lower delay: please join the [Discord](https://discord.gg/muWHkwHymq) or open an issue
    with your results.
- [Parsec Virtual Display Driver](https://github.com/nomi-san/parsec-vdd) (signed; also ships with Parsec).
- [ViGEmBus](https://github.com/nefarius/ViGEmBus) for virtual controllers.
- Wired Ethernet is recommended.

**TV or phone (client)**
- Android 9 (API 28) or later. Android TV for the couch; phones work too (landscape).
- A hardware HEVC decoder is recommended (H.264 works everywhere).

## Build from source

### 1. Host (Windows)

Tools:
- [Rust](https://rustup.rs) stable, MSVC toolchain (1.85 or later; the code uses edition 2024).
- Visual Studio 2022 Build Tools with the **Desktop development with C++** workload
  (MSVC linker and Windows SDK).
- [CMake](https://cmake.org/download/) 3.x (builds the Opus audio library, which is linked into the
  host and the PC client; `pip install cmake` works too). If `cmake` is not on PATH, set `CMAKE` to its full path.
- Git.

```powershell
git clone https://github.com/<owner>/Veylith.git
cd Veylith
cargo build --release --workspace     # builds veylith-host.exe and test-pattern.exe
cargo test --workspace                # optional: unit tests
```

The binaries end up in `target\release\`. Keep `veylith-host.exe` and `test-pattern.exe` together.

Install the two drivers listed under Requirements, using their own installers. Veylith never
installs drivers or changes system settings itself.

### 2. Client (Android)

Tools:
- JDK 21. Android Studio's bundled one works: `C:\Program Files\Android\Android Studio\jbr`.
- Android SDK with platform **android-36.1** and any recent build-tools (install them from Android Studio's SDK Manager).

```powershell
cd client\android-tv
# point Gradle at your SDK (this file is gitignored)
Set-Content local.properties 'sdk.dir=C\:/Users/<you>/AppData/Local/Android/Sdk'
$env:JAVA_HOME = "C:\Program Files\Android\Android Studio\jbr"
.\gradlew.bat assembleRelease         # app\build\outputs\apk\release\app-release.apk
.\gradlew.bat testDebugUnitTest       # optional: JVM unit tests
```

The release APK is optimised (not debuggable) and, for now, signed with the Android debug key, so you
can install it on your own devices but not publish it. On macOS/Linux use `./gradlew` and a
`sdk.dir=/path/to/Android/sdk` line.

### 3. Package (optional)

```powershell
.\tools\release.ps1     # dist\Veylith-Setup-<version>.exe, dist\Veylith-Android-<version>.apk, PC client
```

The setup wizard is built with [Inno Setup 6](https://jrsoftware.org/isdl.php) (`tools\installer\veylith.iss`);
a per-user install of Inno Setup is enough.

Official releases are built by GitHub Actions (`.github/workflows/release.yml`): push a tag `v<version>` matching
`Cargo.toml`, and the workflow builds the installer, the PC client and the signed APK and publishes them with
checksums. Local Android release builds are signed with your debug key unless
`VEYLITH_KEYSTORE`, `VEYLITH_KEYSTORE_PASSWORD` and `VEYLITH_KEY_ALIAS` point at a release key.

### 4. Install the app

**Android TV:** turn on *Developer options → Network debugging* (or USB debugging), then:

```powershell
$adb = "$env:LOCALAPPDATA\Android\Sdk\platform-tools\adb.exe"
& $adb connect <tv-address>:5555      # accept the prompt on the TV
& $adb install -r app\build\outputs\apk\release\app-release.apk
```

**Phone:** copy the APK to the phone and open it, or use `adb install` over USB.

## First run

1. **Start the host**
   ```powershell
   .\target\release\veylith-host.exe serve --tray        # tray icon; click it for the dashboard
   .\target\release\veylith-host.exe autostart on        # optional: start with Windows
   ```
   The first time, Windows Firewall asks about `veylith-host.exe`: allow it on **private networks**. It
   uses TCP and UDP port 48100. Logs go to `%LOCALAPPDATA%\Veylith\host.log`.
2. **Open Veylith on the TV.** Your PC appears under *PCs on your network* (or type its address).
3. **Pair.** Select the PC; the PC shows a 6-digit PIN. Enter it on the TV. Pairing happens once per device.
4. **Play.** Pick a game and press A. *Test Pattern* is a built-in check that needs no game.
   In a game, press **Back** on the remote (or hold **Start + Select** on the pad) for the menu.
5. **Tune (optional).** On the TV, *Settings → Test connection* suggests a bitrate and resolution.
   On the PC, the dashboard's *Library* page adds games that aren't on Steam.

Useful commands:

```powershell
.\target\release\veylith-host.exe devices list                 # paired devices
.\target\release\veylith-host.exe devices remove <fingerprint> # revoke one (it disconnects at once)
.\target\release\veylith-host.exe autostart off
.\target\release\veylith-host.exe phase1 --mode 1920x1080@60 --seconds 5   # hardware self-test
```

## Tips

- **Lowest latency on a TV:** set the TV's picture mode to *Game* (or *PC*/*Monitor*) and turn off
  motion smoothing. TV picture processing can add more delay than the whole stream.
- **Run Settings → Find best video output once on each TV** and leave Video output on
  *Automatic*. On TVs that process video heavily, the Graphics outputs skip that processing
  (see [Low delay on TVs that aren't made for gaming](#low-delay-on-tvs-that-arent-made-for-gaming)).
  They work best at 1080p.
- **Resolution:** the TV setting is the resolution the game renders at on the PC. 1440p looks
  sharper, but the game also has to reach 60 fps at 1440p. 4K costs about 10 ms extra on slower TVs.
- **Choppy but low bitrate?** Check the game's frame rate on the PC first; the stream can't send
  frames the game doesn't draw.

## Security

Pairing, encryption and what the host will and won't do are described in [SECURITY.md](SECURITY.md).
In short: only paired devices can talk to the host, every packet is authenticated, the host only
launches games from its own library, and it never opens ports to the internet. Don't forward port
48100 on your router; use a VPN such as Tailscale for remote play.

## Project status

A working prototype, tested end to end on an AMD RDNA2 GPU with a MediaTek-based Android TV and an
Android phone. NVIDIA and Intel GPUs and other TVs need testers; see [Contributing](CONTRIBUTING.md).

Documents: [PROTOCOL.md](PROTOCOL.md) · [SECURITY.md](SECURITY.md) ·
[CONTRIBUTING.md](CONTRIBUTING.md) · [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)

## License

Veylith is free software, licensed under your choice of the [MIT License](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE). Contributions are accepted under the same terms. Third-party code
and the separately installed drivers are listed in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
