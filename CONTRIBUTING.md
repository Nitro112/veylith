# Contributing to Veylith

Thanks for helping! The most useful things right now:

1. **Testing on hardware we don't have:** NVIDIA and Intel GPUs, other Android TVs / Google TV
   devices and phones. A bug report or a "works on my setup" note with numbers helps a lot.
2. **Bug reports** with logs (see below).
3. **Code:** fixes and features. For anything big, open an issue first so we can agree on the approach.

## Reporting a bug

Use **Issues → New issue → Bug report**. Please include:

- Veylith version (host tray menu or dashboard, and the app's Settings screen).
- PC: Windows version, GPU model and driver version.
- Client: device model (e.g. TV brand and model) and Android version, or the PC client.
- The **video output** and codec in use (app Settings) and your network (wired / Wi-Fi).
- The host log: `%LOCALAPPDATA%\Veylith\host.log` (attach the part around the problem).

Security problems: please don't open a public issue, see [SECURITY.md](SECURITY.md).

## Testing a GPU or TV

Hardware reports are welcome as issues with the **Hardware report** template. Useful numbers:

- The stats overlay on the TV (fps, delay, bitrate) during a game or the built-in *Test Pattern*.
- *Settings → Find best video output* results on Android TV.
- For a GPU, the host's encoder line from `host.log` (search for `video encoder`) and the output of:
  ```powershell
  veylith-host.exe encode-test --mode 1920x1080@60 --seconds 5 --bitrate 20
  ```
  (run from the install folder, `%LOCALAPPDATA%\Programs\Veylith`, while no stream is running).

## Building

See [Build from source](README.md#build-from-source) in the README. Before sending a pull request:

```powershell
cargo build --workspace
cargo test --workspace
cargo clippy --workspace
```

and for the Android app (`client/android-tv`):

```powershell
.\gradlew.bat assembleDebug testDebugUnitTest
```

## Pull requests

- Keep a pull request to one topic; describe what changed and **how you tested it** (which hardware).
  Changes to streaming, capture or encoding should be tried on real hardware, not just compiled.
- Say where a number came from: measured values in comments or docs should come with the command
  or setup that produced them.
- Third-party interfaces (driver IOCTLs, encoder SDKs, Windows APIs) must follow a public source;
  name it in the module docs.
- Insecure shortcuts for testing must be off by default, have `insecure` in the flag's name and be
  listed in [SECURITY.md](SECURITY.md).
- By contributing you agree that your contribution is licensed under MIT OR Apache-2.0, like the
  rest of the project.
