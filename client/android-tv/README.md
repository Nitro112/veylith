# Veylith Android TV client

Native Kotlin client (plain Views, no WebView, no third-party dependencies) for **protocol v1**
(`../../PROTOCOL.md` "Production session protocol v1"): TLS 1.3 control channel with an AndroidKeyStore identity,
PIN pairing, per-host fingerprint pinning, AES-128-GCM sealed media. The old unencrypted Dev stream v0 is only
reachable through a debug intent extra (see "Insecure dev stream v0").

## Build

Requires JDK 21 (Android Studio's bundled JBR works) and the Android SDK
(platform `android-36.1`, any installed build-tools). Create `local.properties`
(gitignored): `sdk.dir=C\:/Users/<you>/AppData/Local/Android/Sdk`.

Versions: Gradle 9.4.1 (wrapper), AGP 9.2.1 (built-in Kotlin), minSdk 28, target/compileSdk 36 (minor 1).

```powershell
$env:JAVA_HOME = "C:\Program Files\Android\Android Studio\jbr"
.\gradlew.bat assembleDebug          # app\build\outputs\apk\debug\app-debug.apk
.\gradlew.bat testDebugUnitTest      # JVM unit tests (SecureProtocolTest, FrameReassemblerTest, GamepadTest, AudioTest, ...)
```

## Install and launch

```powershell
$adb = "$env:LOCALAPPDATA\Android\Sdk\platform-tools\adb.exe"
& $adb connect <tv-ip>:5555
& $adb install -r app\build\outputs\apk\debug\app-debug.apk
& $adb shell am start -n dev.veylith.tv/.MainActivity                       # host screen
& $adb shell am start -n dev.veylith.tv/.MainActivity --es host 192.168.x.y --ez autoconnect true
& $adb logcat -s VEYLITH
```

On the PC run `veylith-host serve` (TCP + UDP 48100; the Windows firewall must allow the veylith-host executable you run
inbound, see "Firewall" below).

## Using it (remote or gamepad: D-pad navigates, A / OK selects, B / BACK goes back)

1. **Host screen** (`MainActivity`): hosts advertised on the LAN (`_veylith._tcp` mDNS, NsdManager; shows
   "paired" / "not paired" / "KEY DIFFERS FROM PAIRED" using the TXT `fp` hint, which is never trusted) and a manual
   IP field (`ip` or `ip:port`) + Connect. Settings, Forget pairing.
2. **Pairing** (`PairActivity`, first connection to a host): the TV sends PAIR_REQUEST, the PC console shows a
   6-digit PIN (and prints `PAIRING_PIN <pin>` on stdout). Type it with the remote's number keys or the on-screen
   keypad (D-pad/gamepad), OK. The 20 commitment rounds run (~0.6 s on the TV), the host fingerprint is pinned
   (SharedPreferences `gs`, key `pin.<host>`). A wrong PIN fails in the first round whose bit differs; the PIN is then
   invalid, OK/A requests a new one. After 3 failed attempts the host locks pairing until it restarts.
   Automated: `adb shell input text <pin>; adb shell input keyevent ENTER`.
3. **Later connections**: TLS, fingerprint compared with the pin (mismatch: "HOST KEY CHANGED", not connecting),
   HELLO, library. No PIN.
4. **Library** (`LibraryActivity`): grid of LIBRARY entries with cover art (ARTWORK `cover`, cached in
   `cacheDir/art/`), title tile without cover (e.g. Test Pattern), hero image of the focused game as background,
   focus ring + scale. A launches (LAUNCH with the Settings values); an overlay shows PreparingDisplay /
   LaunchingGame until the host pushes Streaming (B cancels = STOP). "Resume <game>" appears while a session runs.
5. **Stream** (`StreamActivity`): sealed media to `SESSION.media_port`; sealed HELLO every 1 s, PING, IDR_REQUEST,
   INPUT_GAMEPAD; datagrams that fail to open are dropped and counted (overlay "rejected datagrams"). A banner shows
   host states (Reconnecting, Stopping, Error) and "Waiting for video". **In-stream menu**: remote BACK, or gamepad
   START+SELECT held 1 s: Resume / Stop game (STOP, back to the library when the host reports Idle) / Leave stream
   (game keeps running; Resume from the library) / Stats overlay. Gamepad input is not forwarded while the menu is
   open (neutral state is sent when it opens). Remote MENU/INFO or pad SELECT+Y toggles the stats overlay.
6. **Settings**: resolution (default 1920x1080), fps (60), bitrate (20 Mbit/s), codec (Auto = HEVC if a hardware
   HEVC decoder exists, else H.264; or H.264 only).

The control connection PINGs every 5 s once authorised (the host closes it after 30 s of silence); if it drops during
a stream the stream screen reconnects every 3 s (HELLO makes the host push the current session).

Source map: `ClientIdentity.kt` (KeyStore key), `ControlClient.kt` (TLS, request/reply by id, pushes, pairing),
`ControlProtocol.kt` + `Json.kt` (framing, messages), `Pairing.kt` (PIN bits, HMAC commitments, ClientPairing state
machine), `MediaCrypto.kt` (sealer/opener/replay window), `AppState.kt` (`HostSession`, `Prefs`).
JVM tests: `SecureProtocolTest` (14) checks commitments, PIN bit order, frames and sealed datagrams against vectors
printed by `cargo run -p veylith-session-security --example kat_vectors`, runs full pairings against a Kotlin port of the
host state machine (wrong PIN, MITM fingerprints, out-of-order), and the replay window like media.rs.

### Firewall
The PC's Windows Firewall decides per executable. On the development PC `target\release\veylith-host.exe` is allowed
inbound and `target\debug\veylith-host.exe` is blocked (rules created by earlier prompts), so test the TV against the
release build (or allow the debug exe yourself). Symptom when blocked: "No answer from the host (timeout)".

### Insecure dev stream v0
Start with `--ez insecure_dev_stream true` to show a red "INSECURE dev stream v0 (unencrypted)" button on the host
screen; it streams from `veylith-host stream --insecure-dev-stream` as before (BACK exits). Listed in SECURITY.md.

## Behaviour summary (media, both modes)

HELLO (v1: the session's width/height/fps) and PING are sent every 1 s. IDR_REQUEST is sent at most once per
100 ms while waiting for an IDR (also at start). Frames are reassembled per frame_id; a newer complete
frame drops older incomplete ones; after any loss non-IDR frames are discarded until an IDR. The
MediaCodec H.264 decoder is created after the first STREAM_INFO, renders straight to the SurfaceView
with `releaseOutputBuffer(render=true)`. Logs use tag `VEYLITH`.

Overlay: received/decoded fps, bitrate, frames dropped (incomplete), IDR requests, decode latency
(queueInputBuffer to output available, avg/max) and **Network RTT** (PING/PONG; this is not end-to-end latency).

## Controllers (stream screen)

- Gamepads (SOURCE_GAMEPAD / SOURCE_JOYSTICK) are forwarded as INPUT_GAMEPAD (up to 4 pads, slot assigned in order of
  first input per InputDevice id) and never trigger Android navigation while no menu is open. Combos: START+SELECT held
  1 s = in-stream menu (v0: exit); SELECT+Y = stats overlay (not forwarded).
- Input is sent on every state change from the `veylith-input` thread plus a re-send of each connected pad every 100 ms;
  removing a controller sends a final connected=0 packet. Axes use the device's `flat` as deadzone; Y axes inverted to
  XInput convention. In v1 every input datagram is sealed like all other media.

## Audio (AUDIO 0x13, PCM s16le)

- `Protocol.parseAudio` validates the datagram (type, codec 0, channels 1/2, rate > 0, frames > 0, payload length ==
  frames*channels*2) and returns null otherwise (counted as "bad pkts" in the overlay).
- The network thread only parses and calls `AudioPlayer.onPacket`, which pushes into `AudioJitterBuffer` (short
  synchronized copy; never touches AudioTrack). Thread `veylith-audio` owns the `AudioTrack` (USAGE_GAME,
  CONTENT_TYPE_MOVIE, PCM16, MODE_STREAM, PERFORMANCE_MODE_LOW_LATENCY, buffer = max(minBufferSize, 2 x 5 ms)),
  created from the first packet's rate/channels, and writes 5 ms chunks. Stopped and released with the stream
  surface (`StreamClient.stop`).
- `AudioJitterBuffer` (pure Kotlin): prefill 20 ms, max 60 ms (drop oldest packets), gap <= 20 ms -> silence of the
  missing length, larger gap -> resync without fill, late/duplicate (wraparound-aware) dropped, underrun -> silence and
  re-prefill. Overlay line: `Audio: buffered X ms, underruns N, drops N (gaps N, bad pkts N)`.
- Not handled: sample-rate/channel change mid-stream (packets with a different format are ignored), clock drift
  between host and TV audio clocks (only the 60 ms cap bounds latency), Opus.

## Needs manual verification on a real Android TV

Audio (never run on a device):
- Game audio is audible on the TV; no crackling at idle (underruns should stay ~0 on wired LAN).
- A/V sync impression is acceptable (audio is not scheduled against video; both play on arrival).
- No growing latency over 10 minutes: overlay `buffered` stays <= ~60 ms and audio does not drift behind video
  (clock drift is handled only by dropping the oldest packets, which may click).
- `logcat -s VEYLITH`: `audio configured: 48000 Hz, 2 ch` and `AudioTrack buffer ... perf mode=1` (low latency granted).

Nothing here was run on a device or emulator at the time of writing (only built and unit-tested on JVM).

- Hardware decoder selection: logcat `VEYLITH` lines `candidate ...` / `chosen decoder` / `decoder started`
  (`hw=true` expected, not `c2.android.*` / `OMX.google.*`).
- Low-latency support: `lowLatencyFeature=true` per codec, and `configured low-latency=1` on API 30+.
  Vendor keys (`vendor.qti-ext-dec-low-latency.enable` etc.) are unverified hints.
- D-pad focus: host field and Connect button show a white focus ring; Enter on the field opens the IME;
  IME "Go" connects.
- Overlay: toggles with MENU/Y/INFO on the actual remote/gamepad; values update about twice a second.
- Immersive mode and keep-screen-on; surface recreation (HOME and back) reconnects cleanly.
- Loss recovery on Wi-Fi: IDR requests appear and video resumes; decoder restart after codec error.
- Controllers (INPUT_GAMEPAD, never run on hardware): Xbox (BT/USB), PlayStation (DualShock 4/DualSense; check
  that triggers arrive on LTRIGGER/RTRIGGER or BRAKE/GAS, right stick on Z/RZ, and L2/R2 do not also send
  extra keycodes), and a generic pad. Verify on the host: all buttons, D-pad (hat and keys), both sticks (no
  drift at rest, Y direction up = up), triggers 0..255, overlay shows `Pads: N, input sent: ~10/s` idle.
- B/START/SELECT on a pad must not leave the stream; SELECT+Y toggles overlay; START+SELECT hold 1 s exits.
- Unplug / power off a controller: host should unplug the virtual pad; second/third controller get pad 1/2.
- Remote BACK still exits the stream screen; remote MENU/INFO toggles the overlay.
- Banner shows in the leanback launcher.

## Developer settings and latency instrumentation

Intent extras (passed through MainActivity to the stream; no rebuild needed), see `DecoderConfig.kt`:
`--es decoder <codec name>` (force; default auto = hardware first, automatic fallback to the next candidate after 3 failures),
`--ei formatTier 0..4`, `--ez noSurface true` (ByteBuffer output, no rendering), `--es pts seq|real|const`,
`--ez frameRate true`, `--es release render|ts`, `--es trail aud|sc|none` (default `aud`: append an AUD NAL after every
access unit; this removes the MTK decoder's one-frame hold, ~24 ms -> ~7 ms), `--ei codecs N` (HELLO bitmask override),
`--ei audioTarget MS`, `--ei audioCap MS`, `--ei audioTrackFrames N` (default 1920),
`--es output direct|graphics|yuv` (video output for this launch, overrides Settings; `yuv` = "Graphics 60 fps",
YuvVideoRenderer), `--ez vdecLowLatency true` (MediaTek `vdec-lowlatency=1`; measured no gain on MT5887).
Use `am start -S` so a running app picks up new extras.
HELLO advertises HEVC (bit1) only if a hardware HEVC decoder exists; STREAM_INFO codec 2 creates a video/hevc decoder.

Every 5 s the app logs `STATS ...` (tag VEYLITH): queue (arrival -> queueInputBuffer), decode (queue -> output available),
render/renderCb (OnFrameRendered; the MTK timestamp is not in the nanoTime domain so only callback delay is shown), total,
and pipeline depth, as window and run totals (first 5 s excluded), plus `AUDIODIAG` lines every 2 s (arrival rate/jitter,
consumption rate, write durations, AudioTrack fill/underruns, jitter-buffer level, drops, squeezed frames). The same data is in the overlay.
JVM tests: 53 (39 earlier + 14 in SecureProtocolTest).
