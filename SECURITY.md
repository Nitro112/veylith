# Security

## Reporting a vulnerability
Please report security problems privately, not in a public issue: use GitHub's
**Security → Report a vulnerability** on this repository. Include the Veylith version, what an
attacker needs (same network? a paired device?) and how to reproduce it. You'll get an answer
as soon as possible, and fixes are released before the details are made public.

## Overview
LAN-only does not mean trusted. The host can launch programs, so its control
interface is a remote execution surface and is designed as one.

## Threat model (initial)
* Attacker on the same LAN (guest Wi-Fi, compromised IoT device) who can send
  packets to the host and observe traffic.
* Out of scope for now: a local attacker with the user's Windows account.

## Design
**Implemented in `veylith-host serve` (2026-12-17, verified on loopback with
`veylith-host client-test`):** TLS 1.3 mutual-auth control
channel, PIN pairing, fingerprint authorisation (unpaired → `unauthorized`),
library-id-only launches, sealed AES-128-GCM media with replay window,
revocation via `veylith-host devices remove` (connections closed and the session
ended within 2 s). **Android client v1 implemented and verified on the
TV (2026-12-17):** AndroidKeyStore identity, TLS 1.3 mutual
auth, PIN pairing, per-host pinning, sealed media. **Pending:**
LAN-interface-only binding (serve binds the address given, default
`0.0.0.0:48100`).

| Control | Design |
|---|---|
| Pairing | Host shows a 6-digit PIN (valid 120 s, single-use); Bluetooth-SSP-style passkey entry over the TLS channel: 20 HMAC-SHA256 bit commitments bound to both connection fingerprints. 3 consecutive failed attempts lock pairing until a local unlock. **Library implemented + tested** (`veylith-session-security::pairing`); host/client integration pending. |
| Identities | Host and each client hold ECDSA P-256 keys + self-signed certificates (host: rcgen, `%LOCALAPPDATA%\Veylith\identity\`; client: AndroidKeyStore). Identity = SHA-256 fingerprint of the certificate; after pairing each side pins the other's fingerprint (host: `paired.json`). **Library implemented** (`identity`, `devices`); integration pending. |
| Transport security | Control: TLS 1.3 only over TCP (rustls, ring provider), mutual certificate authentication, authorisation by pinned fingerprint, no session resumption. Media: UDP datagrams sealed with AES-128-GCM (per-session key sent over TLS, direction-tagged counter nonce, 1024-entry replay window). **Library implemented + tested** (`tls`, `media`); host/client integration pending. |
| Client identity (Android) | ECDSA P-256 key generated in AndroidKeyStore (`ClientIdentity.kt`, alias `veylith-client-v1`, PURPOSE_SIGN, digests SHA-256 + NONE: Conscrypt signs TLS 1.3 CertificateVerify for keystore keys as a raw-digest "NONEwithECDSA" upcall), not exportable; the keystore issues the self-signed certificate (subject `CN=Veylith TV client`, random serial, 30-year validity). Fingerprint = SHA-256 of the certificate DER. **Verified on the TV**: the host accepts the handshake and sees the same fingerprint the app logs. App data backup is disabled (`allowBackup=false`). |
| Host pinning (Android) | `ControlClient.kt` accepts any host certificate in the TLS 1.3 handshake (TLS still proves key possession), then `HostSession.connect` compares SHA-256(host cert) with the pin stored per host address in SharedPreferences `gs` (`pin.<host>`). Mismatch → connection closed before any request, "HOST KEY CHANGED" screen (re-pair only by explicit "Forget and re-pair"). No pin → only PAIR_REQUEST/pairing rounds are sent; the pin is stored only after all 20 commitment rounds verified and the host's PAIR_OK. mDNS TXT `fp` is shown as a hint only, never trusted. **Verified on the TV** (tampered pin → refused). |
| Revocation | Removing a device from the host's paired list deletes its pinned key; live sessions of that device are closed. Store removal implemented (`PairedDevices::remove`); closing live sessions and the `veylith-host devices` command pending. |
| Launch restriction | Clients request launches by **library entry id** only. The host never accepts paths, command lines or arguments from the network. Entries are created locally (scan or tray UI). |
| Input validation | Every message has a size limit and is parsed into typed structs; unknown types are rejected; controller values are clamped. Control channel: 1 MiB frame limit checked before allocation, direction-aware typed decoding, unknown/unexpected types → `ERROR` (**library implemented**, `framing`); host integration pending. |
| Paths/arguments | Launch commands come from the host's library file; arguments are passed as an argument vector, never through a shell. |
| Exposure | Bind to LAN interfaces; no UPnP, no port forwarding, no cloud relay. The host dashboard opens no port (in-process WebView2 + custom protocol; foreign navigation/IPC refused). |
| Privileges | Host runs as the normal user. Driver installation is a separate, explicitly approved step. |

## Development-only exceptions
Any insecure shortcut used to reach a vertical slice must be (a) off by
default, (b) behind a flag whose name contains `insecure`, (c) listed here.

| Exception | Flag | Remove by |
|---|---|---|
| Unencrypted, unauthenticated UDP video test stream (superseded by `veylith-host serve`; the Android client speaks v1 by default since 2026-12-17) (Phase 3 slice 1); `veylith-host stream` refuses to start without the flag, logs a warning and binds 127.0.0.1 unless `--bind` is given; kept only as a measurement tool. Client side: only via the `insecure_dev_stream` intent extra | `--insecure-dev-stream` | when the decoder/latency tooling moves to v1 |
| Android client: Dev stream v0 button (unencrypted), hidden unless MainActivity is started with the intent extra; the stream screen shows `[INSECURE v0]` in the overlay | `--ez insecure_dev_stream true` | together with `--insecure-dev-stream` |
| `PAIRING_PIN <pin>` line on `veylith-host serve` stdout (for local automated tests; the PIN never goes over the network; anyone who can read the host's stdout can already read its keys) | n/a | host UI (tray) shows the PIN |
| `--app EXE ARGS` on `encode-test`/`stream` runs a local command given on the host's own command line (never from the network) | n/a (local CLI only) | replaced by library entries (Phase 4/5) |

## Speed test (2026-12-17)
`SPEEDTEST` is accepted only from an authorised (paired) client and only while
no session runs. The host sends up to 200 Mbit/s for ~6 s, but only to the UDP
address of a datagram authenticated with the one-off key it just gave that
client over TLS, so the burst cannot be aimed at a third party. One test at a
time (it holds the media port).

## Desktop streaming (2026-12-18)
"Desktop" (`builtin:desktop`) streams the host's primary monitor as it is, plus all system audio
except the host's own (process loopback, exclude mode). Anything on that screen (mail, password
managers, notifications) reaches the paired device. Therefore:
- **Opt-in, off by default:** dashboard → Settings → "Show Desktop in the library"
  (`settings.json` `desktop_in_library`). While off, the entry is not listed and LAUNCH of
  `builtin:desktop` fails with `not_found` (the id is resolved against the listed library).
- Same authorization as games: only paired devices over the sealed protocol v1 session.
- Nothing is launched, moved or closed on the host; STOP only ends the capture.
- Keyboard and mouse (2026-12-18): INPUT_MOUSE / INPUT_KEY are applied **only in Desktop sessions**,
  only from the session's current client address, and only after the datagram passed AES-GCM
  authentication and the replay window (sealed media, same as gamepads). Game sessions ignore them.
  The host injects with `SendInput`: Windows itself blocks injection into elevated windows (UIPI)
  and the secure desktop (UAC prompts, lock screen, Ctrl+Alt+Del cannot be sent). All keys and
  buttons are released after 500 ms without input and when the session ends.
- The mouse pointer is drawn into the stream (Desktop only).

## PC client (2026-12-18)
- Same trust model as the TV client: TLS 1.3 with a per-PC client certificate
  (`%LOCALAPPDATA%\Veylith\client\identity`), PIN pairing on first contact, host fingerprint pinned
  in `hosts.json`; a host whose fingerprint is not pinned gets no HELLO before pairing.
- LAN discovery (mDNS `_veylith._tcp`) is a display hint only; the address a user picks still has to
  present the pinned certificate.
- The UI is a WebView page served from an in-process `vl://` protocol: nothing listens on the network;
  navigation away from the app origin is refused and IPC from other origins ignored.
- Media is the sealed v1 transport (AES-128-GCM, per-session key from the TLS control channel).
- The client opens no inbound port: it sends first from an ephemeral UDP socket.
- `--auto-launch` / `--quit-after` / `pair --pin-file` are test conveniences, not insecure shortcuts
  (pairing still needs the PIN shown on the host).

## Keyboard and mouse in games (2026-12-18)
- Host setting "Keyboard and mouse in games" (dashboard, on by default; `game_input` in settings.json):
  INPUT_KEY/INPUT_MOUSE from the session's current client are injected in game sessions too, not
  only in Desktop sessions. A paired device can then type into whatever has the focus on the PC
  (e.g. Alt+Tab out of the game), so turn it off if others use your paired devices.
- In game sessions the injected cursor is clamped to the virtual display's rectangle after every
  move, so it cannot drive the physical monitors.

## Automatic bitrate, stats, phone keyboard, Wake-on-LAN (2026-12-20)
- INPUT_TEXT is handled exactly like INPUT_KEY: only from the session's current client, only where
  keyboard input is allowed (Desktop sessions, or games with "Keyboard and mouse in games"). It can type
  any text into the focused window, as a keyboard could.
- HELLO_OK `mac`: the MAC address of the host adapter the connection uses. HELLO is answered only for
  paired devices (`handle` rejects unpaired requests), so only paired devices learn it; on the LAN it is
  visible through ARP anyway. Clients store it to send Wake-on-LAN broadcasts (UDP 9 and 7); a magic
  packet can only wake the PC, never run anything.
- HOST_STATS (fps, bitrate, encode time) goes inside the sealed media channel like all media.

## Shut down / restart / sleep from paired devices (2026-12-20)
- POWER is refused (`power_disabled`) unless "Shut down from paired devices" is on in the host
  dashboard (settings.json `remote_power`, default false: opt-in, user decision). Only paired devices,
  never while another device is playing. The sender's own session is ended first.
- Shutdown/restart use `shutdown.exe /t 0` without `/f`, so unsaved work in other apps is not discarded
  (such an app can hold the shutdown on the PC's screen). Sleep enables SE_SHUTDOWN_NAME in the host's
  own token (a privilege every interactive user has) and keeps wake events on, so Wake-on-LAN works.
