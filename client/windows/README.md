# Veylith PC client (`veylith.exe`)

Streams games from a Veylith host to another Windows PC. It uses the same protocol as the Android TV client (PROTOCOL.md v1).

## Requirements
- Windows 10 1809 or later, or Windows 11.
- The WebView2 runtime. It ships with Windows 11 and current Windows 10.
- A GPU with hardware video decoding. H.264 always works. HEVC is used when a decoder is installed (on Windows 11, "HEVC Video Extensions").

## Install
`Veylith-PC-Client-<version>.exe` is the whole client:
- Run it and answer **Yes** to install it for your user (no admin rights needed). It adds Start menu and desktop shortcuts and an Installed apps entry, then starts.
- **No** runs that copy without installing.
- If the WebView2 Runtime is missing, the client offers to install it from Microsoft.
- Uninstall from Windows Settings → Installed apps, or run `veylith --uninstall`.

## Build and run
```powershell
cargo build --release -p veylith-client
.\target\release\veylith.exe
```
1. A short splash appears.
2. The client lists the PCs on the network, from mDNS `_veylith._tcp`. You can also type an address.
3. Pair once with the PIN shown on the host. After that the client reconnects to the last PC automatically.
4. Pick a game. It opens in a stream window:
   - **F11** toggles full screen.
   - Closing the stream window stops the game on the host.

In the stream window:
- **Ctrl+Alt+M** opens the Veylith menu (Back to game, Settings, Stop game; in Desktop sessions also Monitor 1, 2, 3…).
- **Ctrl+Alt+1…9** (Desktop sessions) shows that monitor of the PC, numbered left to right.
- **Ctrl+Alt** frees the mouse; click the stream to capture it again.
- **F11** toggles full screen.

Controllers (XInput, pads 0–3) always reach the game. Keyboard and mouse reach Desktop sessions, and games too when the host allows it (Dashboard → Settings → "Keyboard and mouse in games", on by default).

## Settings
- **Resolution:** this display, 1080p, 1440p or 4K. The game on the host runs at this size, and the window scales it to fit.
- **Frame rate**
- **Bitrate**
- **Sound plays on:**
  - this PC only (muted on the host),
  - both,
  - the host only.
- **Stream window:** full screen or windowed.

## Command line (setups without a mouse, tests)
| Command | |
|---|---|
| `veylith pair <address> [--pin-file <file>]` | Pairs from the console. The PIN is read from the file once it is non-empty, otherwise from stdin. |
| `veylith --auto-launch <game id> [--quit-after <s>]` | Connects to the last PC and starts the game. With `--quit-after`, it stops the game after that many seconds and exits. |

## Data
`%LOCALAPPDATA%\Veylith\client` holds:
- `identity\`: the client certificate and key,
- `hosts.json`: paired hosts with their pinned fingerprints,
- `settings.json`,
- `art\`: the artwork cache,
- `client.log`: release builds only.

To unpair a host on this side, use the ✕ next to it in the list.

## How it works
- **`ui.rs`:**
  - The app window is a WebView page (`client.html`) served from the in-process `vl://` protocol; no socket listens.
  - IPC is accepted from the app origin only.
  - A second window carries the D3D11 swap chain while streaming.
- **`control.rs`:** one worker thread owns the TLS control connection (pairing, HELLO, LIBRARY, ARTWORK, LAUNCH, STOP, keep-alive PING).
- **`stream/`:**
  - **`mod.rs`:** sealed UDP media (`MediaLink`, shared with the host), reassembly, and IDR requests on loss.
  - **`video.rs`:** Media Foundation decoder MFT with an `IMFDXGIDeviceManager`. Decoding is on the GPU in low-latency mode, and the D3D11 video processor draws the frame into a flip-model swap chain with letterboxing.
  - **`audio.rs`:** WASAPI shared-mode playback with a 30–90 ms jitter buffer.
  - **`input.rs`:** INPUT_KEY, INPUT_MOUSE and INPUT_GAMEPAD, with the same loss-tolerant rules as the Android client.
- **`discovery.rs`:** `DnsServiceBrowse`.
