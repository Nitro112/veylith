# Protocol

Two layers are planned:

1. **Production protocol** (planned): QUIC with mutual TLS. Control
   messages run on a reliable stream; media and input are QUIC datagrams using
   the same framing as below.
2. **Dev stream v0** (implemented: host `crates/protocol` + `veylith-host stream`, client `client/android-tv`): the same media framing
   over plain UDP, **unencrypted and unauthenticated**, used only to validate the
   encode → network → decode path. It is off by default and enabled only with
   `--insecure-dev-stream` (SECURITY.md). It must be gone by the end of Phase 3.

All integers are **big-endian**. Datagram payloads stay ≤ 1400 bytes (was 1200 until 2026-12-17) so they
never fragment at the IP level on Ethernet, Wi-Fi or QUIC.

## Dev stream v0

Host listens on **UDP 48100** (`--bind` to change). The client binds **UDP
48101** (ephemeral if busy). With `veylith-host stream --client <tv-ip>` the host
sends STREAM_INFO probes to the client every 500 ms until a HELLO arrives:
host-initiated traffic lets the client's packets through a stateful host
firewall without an inbound rule (dev convenience; production will use an
installer-created rule scoped to the LAN).

### Common header (all datagrams, 4 bytes)

| off | type | field |
|---|---|---|
| 0 | u16 | magic `0x4753` ("GS") |
| 2 | u8 | version = 0 |
| 3 | u8 | message type |

### Client → host

| type | name | body after header |
|---|---|---|
| 0x01 | HELLO | u16 max_width, u16 max_height, u8 max_fps, u8 codecs bitmask (bit0 H.264, bit1 HEVC) |
| 0x02 | IDR_REQUEST | u32 last_good_frame_id |
| 0x03 | PING | u64 client_time_us |
| 0x04 | INPUT_GAMEPAD | see below |
| 0x05 | INPUT_MOUSE | see below (Desktop sessions only) |
| 0x06 | INPUT_KEY | see below (Desktop sessions only) |
| 0x07 | INPUT_TEXT | u32 seq, u8 n ≤ 200, n bytes UTF-8 (cut at a character boundary). Desktop sessions only: the host types the text with KEYEVENTF_UNICODE (independent of the PC's layout), once per seq (newer than the last applied, wrapping). Clients send each text 3 times about 100 ms apart. |

The host streams to the source address of the most recent HELLO. The client
re-sends HELLO every 1 s as a keep-alive; the host stops sending to it after
3 s without HELLO. (v0 serves one client at a time.)

### INPUT_GAMEPAD (type 0x04)

Full controller state, XInput layout. Sent on every state change **and**
re-sent every 100 ms while connected (idempotent; UDP loss heals within one
period). The host neutralises a pad (all released, sticks centred) when it
receives nothing for that pad for 500 ms, so buttons never stick after a
disconnect.

| off | type | field |
|---|---|---|
| 4 | u8 | pad index 0–3 (local player number) |
| 5 | u8 | flags: bit0 = connected (0 = controller removed: host unplugs the virtual pad) |
| 6 | u32 | sequence (per pad, increments on every send incl. re-sends; host ignores older) |
| 10 | u16 | buttons, XInput bits: 0x0001 DPAD_UP, 0x0002 DPAD_DOWN, 0x0004 DPAD_LEFT, 0x0008 DPAD_RIGHT, 0x0010 START, 0x0020 BACK, 0x0040 LTHUMB, 0x0080 RTHUMB, 0x0100 LB, 0x0200 RB, 0x0400 GUIDE, 0x1000 A, 0x2000 B, 0x4000 X, 0x8000 Y |
| 12 | u8 | left trigger 0–255 |
| 13 | u8 | right trigger 0–255 |
| 14 | i16 | left stick X (−32768…32767, right = positive) |
| 16 | i16 | left stick Y (up = positive, XInput convention) |
| 18 | i16 | right stick X |
| 20 | i16 | right stick Y (up = positive) |

Total 22 bytes. Android mapping: `AXIS_X/AXIS_Y` → left stick (negate Y),
`AXIS_Z/AXIS_RZ` → right stick (negate Y), `AXIS_LTRIGGER/AXIS_BRAKE` and
`AXIS_RTRIGGER/AXIS_GAS` → triggers, `AXIS_HAT_X/HAT_Y` or DPAD keycodes →
D-pad, `BUTTON_A/B/X/Y` → A/B/X/Y (Android uses the Xbox labels for
positions), `BUTTON_L1/R1` → LB/RB, `BUTTON_THUMBL/R` → LTHUMB/RTHUMB,
`BUTTON_START` → START, `BUTTON_SELECT` → BACK, `BUTTON_MODE` → GUIDE.

### INPUT_MOUSE (type 0x05) — Desktop sessions only

| off | type | field |
|---|---|---|
| 4 | u32 | sequence (increments on every send; host ignores older/repeated) |
| 8 | i16 | dx, relative movement (right = positive) |
| 10 | i16 | dy (down = positive) |
| 12 | u8 | buttons held now: 0x01 left, 0x02 right, 0x04 middle, 0x08 X1, 0x10 X2 |
| 13 | i16 | wheel, Windows units (120 = one notch, positive = away from the user) |
| 15 | i16 | horizontal wheel (positive = right) |

Total 17 bytes. Sent on every change; re-sent every 100 ms (dx = dy = 0) while a button is held.
Lost datagrams lose only movement; buttons are state, so they heal with the next datagram.

### INPUT_KEY (type 0x06) — Desktop sessions only

| off | type | field |
|---|---|---|
| 4 | u32 | last_seq: sequence of the newest event below (or of the last event ever, in keep-alives) |
| 8 | u8 | n ≤ 8: number of events, oldest first; event i has sequence last_seq − (n − 1 − i) |
| 9 | n × (u16 code, u8 flags) | physical key: Windows set-1 scan code, + 0x100 for E0-prefixed (extended) keys; flags bit0 = down. The host injects scan codes, so the PC's keyboard layout applies |
| … | u8 | m ≤ 16: keys held now |
| … | m × u16 | held key codes |

Every datagram repeats the last ≤ 8 events (the host applies only sequences it has not seen), so
a lost datagram is healed by the next one; the held list (keep-alive every 100 ms while any key is
held) releases keys whose key-up was lost. The host releases all keys and buttons after 500 ms
without INPUT_MOUSE / INPUT_KEY.

### Host → client

| type | name | body after header |
|---|---|---|
| 0x10 | VIDEO | see below |
| 0x11 | STREAM_INFO | u16 width, u16 height, u8 fps, u8 codec (1 = H.264, 2 = HEVC), u32 bitrate_kbps. Sent at stream start and every 1 s. |
| 0x12 | PONG | u64 client_time_us (echoed), u64 host_time_us |
| 0x13 | AUDIO | see below |
| 0x14 | RUMBLE | u8 pad, u8 large motor, u8 small motor (0–255, the high byte of XInput's motor speeds), u32 seq. Sent when the game changes the motors, every 100 ms while a motor runs, and twice when both stop. Clients stop the motors after 300 ms without RUMBLE. Older clients ignore it. |
| 0x15 | HOST_STATS | once a second while a client is connected: u16 game_fps×10 (frames the game presented), u16 stream_fps×10 (encoded/sent), u32 bitrate_kbps (encoder target now), u32 max_kbps (the user's choice), u32 sent_kbps, u16 encode_avg (0.1 ms), u16 encode_max (0.1 ms), u8 flags (bit0 automatic bitrate on). Older clients ignore it. |

### VIDEO (type 0x10)

| off | type | field |
|---|---|---|
| 4 | u32 | frame_id (increments per encoded frame, wraps) |
| 8 | u16 | fragment index (0-based) |
| 10 | u16 | fragment count |
| 12 | u8 | flags: bit0 = keyframe (IDR), bit1 = contains parameter sets (H.264 SPS+PPS; HEVC VPS+SPS+PPS) |
| 13 | u8 | codec (1 = H.264, 2 = HEVC) |
| 14 | u16 | reserved (0) |
| 16 | u64 | host timestamp µs: DWM present time of the captured frame (host monotonic clock) |
| 24 | … | fragment payload (≤ 1376 bytes) |

The concatenated payloads of one frame are one Annex-B access unit. Every
IDR carries its parameter sets in-band (H.264 SPS/PPS; HEVC VPS/SPS/PPS,
IDR_N_LP pictures), so a client can start decoding at any IDR.

### VIDEO_FEC (type 0x16) — error correction

Sent after a frame's VIDEO datagrams to clients that list `"fec"` in the control HELLO `features`
(host setting `fec_percent`, default 10; 0 = off). `P` = ceil(fragments × fec_percent / 100), 1 ≤ P ≤ fragments.

| off | type | field |
|---|---|---|
| 4 | u32 | frame_id |
| 8 | u16 | parity index j (0 ≤ j < P) |
| 10 | u16 | fragment count N of the frame (as in VIDEO) |
| 12 | u8 | flags (as in VIDEO) |
| 13 | u8 | codec |
| 14 | u16 | P (parity datagrams of this frame) |
| 16 | u64 | host timestamp µs (as in VIDEO) |
| 24 | u32 | total length of the access unit |
| 28 | … | parity payload: XOR of the data fragments i with i mod P = j, each zero-padded to the length of fragment 0 |

A client rebuilds a group's one missing fragment as parity XOR the group's other fragments; the last
fragment's length is total − (N−1) × fragment length. Consecutive losses up to P fall into different
groups. With FEC on, the host's data fragments are 4 bytes shorter so parity datagrams fit the same size.

### Codec negotiation

The client advertises what its decoder can do in HELLO `codecs` (bit0
H.264, bit1 HEVC; 0 is treated as H.264-only). `veylith-host stream --codec`:

* `auto` (default): HEVC if the current client's HELLO has bit1, else H.264.
* `h264` / `hevc`: fixed; the host warns if the client does not advertise it.

Before any HELLO the host encodes (and probes STREAM_INFO with) H.264 in
`auto` mode. When a client connects — or re-sends HELLO with a different
bitmask — and the wanted codec differs from the running encoder, the host
rebuilds the encoder, sends STREAM_INFO at once with the new codec, and the
first frame is an IDR with parameter sets. The `codec` byte of every VIDEO
fragment and of STREAM_INFO always names the codec of that data; a client
must (re)configure its decoder when it changes, and should only decode from
an IDR carrying `FLAG_PARAMETER_SETS` after a change.

### AUDIO (type 0x13)

Game audio captured with WASAPI process loopback (game process tree only).
Codec: PCM, or Opus for clients that list `"opus"` in the control HELLO `audio` (host setting
`audio_codec`, default `"opus"`).

| off | type | field |
|---|---|---|
| 4 | u32 | sequence (increments per packet, wraps) |
| 8 | u64 | host timestamp µs of the first sample (same host clock as VIDEO) |
| 16 | u8 | codec: 0 = PCM s16 **little-endian** interleaved; 1 = Opus (one packet, RFC 6716) |
| 17 | u8 | channels (2) |
| 18 | u16 | sample rate / 100 (480 = 48 000 Hz) |
| 20 | u16 | frames (samples per channel) in this packet |
| 22 | u16 | reserved (0) |
| 24 | … | payload: PCM frames × channels × 2 bytes, or one Opus packet |

Packets carry 5 ms (240 frames; PCM 960 payload bytes at 48 kHz stereo; Opus ≈ 80 bytes: libopus in
RESTRICTED_LOWDELAY mode, 128 kbit/s, complexity 8). A packet the host fails to encode is sent as PCM.
Silence is still sent (WASAPI delivers silent buffers or none; the host
fills gaps with zeros so the client's clock keeps running).

Client: play with AudioTrack in low-latency/performance mode; keep the
jitter buffer small (target ~20 ms, max ~60 ms): if the queue grows beyond
the max, drop the oldest packets; on a sequence gap insert silence of the
missing length (≤ 20 ms) or skip. Never let audio latency accumulate.

### Client rules
* Reassemble per frame_id. A frame is complete when all `count` fragments arrived.
* **Never wait for old frames.** When fragments of a newer frame complete while
  an older frame is incomplete, drop the older one.
* After any dropped frame, drop every non-IDR frame until the next IDR, and
  send IDR_REQUEST (at most once per 100 ms) until one arrives.
* Submit complete frames to the decoder immediately; render each decoded
  frame as soon as it is available (no presentation-time scheduling).

### Host rules
* Encode the newest captured frame on each tick of the session clock; never
  queue frames.
* On IDR_REQUEST, force the next encoded frame to be an IDR.
* Send fragments of a frame back-to-back; pacing across a frame interval is a
  later optimisation.

## Production session protocol v1 (secure) — specification

Replaces Dev stream v0 for normal use. Two channels:

### 1. Control channel: TLS 1.3 over TCP, host port 48100
* Host and client each have a long-term **ECDSA P-256** key with a
  self-signed X.509 certificate (host: generated once, stored in
  `%LOCALAPPDATA%\Veylith\identity\`; client: AndroidKeyStore,
  non-exportable). Identity = SHA-256 of the DER certificate ("fingerprint").
* TLS 1.3 only, mutual authentication. Each side accepts any certificate in
  the handshake, then **authorises by fingerprint**: the host only serves
  paired client fingerprints (except the pairing messages); the client only
  talks to the pinned host fingerprint (except during pairing).
* Framing on the TLS stream: `u32 length (BE)` + JSON object
  `{"type": "...", ...}` (max 1 MiB; binary artwork is base64 inside
  `ARTWORK` replies). Unknown types → `ERROR`. Every request carries `"id"`
  echoed in the reply.

### 2. Pairing (PIN, MITM-resistant)
Bluetooth-SSP-style passkey entry over the (not yet trusted) TLS channel.
1. Client → `PAIR_REQUEST {name}`. Host shows a fresh random 6-digit PIN
   (= 20 bits r1..r20) in its UI/console; valid 120 s, 3 attempts, then a
   new PIN. The user types the PIN on the TV.
2. For i = 1..20 (A = client, B = host, fpA/fpB = TLS certificate
   fingerprints of this connection, ri = i-th bit of the PIN):
   * A → `PAIR_COMMIT {i, c = HMAC-SHA256(key=Na_i, fpA‖fpB‖ri)}` (Na_i: 16 random bytes)
   * B → `PAIR_COMMIT {i, c = HMAC-SHA256(key=Nb_i, fpB‖fpA‖ri)}`
   * A → `PAIR_REVEAL {i, n = Na_i}`; B verifies A's commitment with its own ri.
   * B → `PAIR_REVEAL {i, n = Nb_i}`; A verifies B's commitment.
   Any mismatch → `PAIR_FAILED`, PIN invalidated. An active MITM learns at
   most one PIN bit per round before being detected (success ≤ 2⁻²⁰).
3. Success: host stores fpA (+ name, date) in `paired.json`; client pins fpB.
   Revocation = removing the entry on the host (`veylith-host devices`).

### 3. Session messages (after authorisation)
| Request (client→host) | Reply |
|---|---|
| `HELLO {client_name, codecs:["h264","hevc"], max_width, max_height, max_fps, audio:["pcm"]}` | `HELLO_OK {host_name, protocol:1, mac?, tailscale?, features?}` (`features`: optional messages the host accepts, e.g. `["client_stats"]`; `mac`: the host adapter of this connection, "aa:bb:cc:dd:ee:ff", for Wake-on-LAN; `tailscale`: the host's Tailscale IPv4 address, 100.64.0.0/10, if any) |
| `LIBRARY` | `LIBRARY {games:[{id,title,source,last_played,has_cover,has_hero,has_logo}]}` |
| `ARTWORK {game_id, kind: cover|hero|logo|header}` | `ARTWORK {game_id, kind, mime, data_b64}` (≤ 1 MiB) |
| `LAUNCH {game_id, width, height, fps, bitrate_kbps, audio?, adaptive_bitrate?}` | `SESSION {state, media_port, key_b64, codec, width, height, fps}` |
| `STOP` (end game) | `SESSION {state:"Idle"}` |
| `ADJUST {bitrate_kbps?, audio?, monitor?}` (change the running game's stream; `monitor`: Desktop sessions show that monitor, 0-based index < SESSION `monitors`, ordered left to right as arranged in Windows) | `SESSION` (current state; `Idle` without a session) |
| `POWER {action: "shutdown"|"restart"|"sleep"}` | `SESSION` (state after ending the sender's own session), or `ERROR power_disabled` unless the host dashboard's "Shut down from paired devices" is on (off by default), `busy` if another device is playing |
| `PING {t}` | `PONG {t, host_t}` |
| `CLIENT_STATS {received_fps_x10, shown_fps_x10, received_kbps, lost_frames, idr_requests, decode_avg_us?, decode_max_us?, client_delay_avg_us?, rtt_us?, audio_buffer_us?, audio_underruns?, decoder?, output?}` (no id) | none. Sent every ~2 s during the sender's own session, only if HELLO_OK `features` contains `"client_stats"`; values cover the time since the previous report. The host keeps the latest for its dashboard (shown while < 6 s old) and logs one every 10 s. |
Host pushes unsolicited `SESSION {state, error?}` on every state change
(Idle, PreparingDisplay, LaunchingGame, Streaming, Reconnecting, Stopping, Error).
Only library ids can be launched; the host never accepts paths/commands.

LAUNCH `audio` (optional, default `"both"`): `"tv"` = stream the sound and mute it on the PC (the PC's output
device is muted, which comes after the capture; the streamed apps' mixer volume is set to 100 % for the
session; both restored when the session ends. A per-app mute is not used: it silenced the capture too), `"pc"` = do not stream sound,
`"both"` = stream and keep it audible on the PC. `ADJUST` changes `bitrate_kbps` (clamped like LAUNCH; the host rebuilds its encoder, so the next frame is an IDR) and/or `audio` of the session the sender owns, without restarting the game; absent fields stay unchanged.

Desktop sessions: `SESSION` also carries `monitors` (how many monitors the PC has) and `monitor` (the streamed one, 0-based; the primary at launch). After `ADJUST {monitor}` the host captures that monitor (scaled to the unchanged stream size, next frame an IDR), moves the mouse pointer to its centre and pushes the updated `SESSION`.

LAUNCH `adaptive_bitrate` (optional, default false): `bitrate_kbps` is a ceiling; the host lowers the encoder bitrate ×0.7 (at most every 1.5 s, floor max(3 Mbit/s, 20 %)) while the client sends IDR_REQUESTs (lost frames) and raises it ×1.15 every 4 s after 8 s without loss, changing the running encoder (no IDR). See host `ratecontrol.rs`. The width/height of Desktop sessions are reduced to
the largest size with the monitor's aspect ratio that fits (SESSION carries the actual size).

### 4. Media channel: encrypted UDP (host port 48100)
Same message layouts as Dev stream v0 (VIDEO, AUDIO, INPUT_GAMEPAD, …), but
every datagram is sealed:

| off | field |
|---|---|
| 0 | u16 magic 0x4753, u8 version = **1**, u8 0x7F ("sealed") |
| 4 | u32 session id (from `SESSION`) |
| 8 | u64 sequence (per direction, starts at 1, never reused) |
| 16 | AES-128-GCM ciphertext of the v0 datagram (including its 4-byte header) + 16-byte tag |

Nonce = 4-byte direction tag (`"H2C\0"` / `"C2H\0"`) ‖ u64 sequence; AAD =
the 16-byte header. Key = 16 random bytes generated by the host per session,
delivered in `SESSION.key_b64` over TLS. Receivers drop datagrams failing
authentication and enforce a 1024-entry sliding replay window. The client's
first sealed datagram (HELLO) tells the host its UDP address; addresses are
otherwise not trusted. Ciphertext overhead: 32 bytes → video fragment
payload reduced to 1344 bytes (datagrams ≤ 1400 bytes since 2026-12-17).

### 5. Implementation notes (normative; `crates/session-security`, `veylith-host serve`)
* PIN bit order: r_i = (PIN >> (i−1)) & 1; the committed bit is one byte
  0x00/0x01; HMAC message = fpA‖fpB‖bit (65 bytes). `c`, `n`: standard
  padded base64.
* `PAIR_REQUEST` reply: `PAIR_REQUEST {id, expires_in_s, rounds}` or
  `PAIR_FAILED {reason}`. After round 20 the client sends `PAIR_OK {}`; the
  host stores the client and replies `PAIR_OK {host_name}`.
* Each PIN is single-use (a failed attempt discloses bits); after 3
  consecutive failed/abandoned attempts pairing is locked until the host
  restarts. MITM bound: ≤ 10⁻⁶ per attempt (10⁶ valid PINs).
* `SESSION` carries `session_id` (u32) in addition to the §3 fields.
* `ERROR {code, message}`; codes: `unknown_type`, `unexpected_type`,
  `bad_request`, `unauthorized`, `not_found`, `busy`, `too_large`, `internal`.
* Media UDP port = `SESSION.media_port` (same number as the TCP port).
  The client sends sealed HELLO (v0 layout) every second; the host streams
  to the address of the latest authenticated datagram.
* Sealed VIDEO fragment payload ≤ 1344 bytes (datagram ≤ 1400 bytes).
* Client C2H sequence: starts at 1 for a session the client launched. A
  client that resumes a session it did not start in its current process
  (e.g. after an app restart; the host may have recorded its earlier
  sequence numbers) starts at the wall clock in µs since the Unix epoch
  (any value above the previously used ones is valid for the host's
  replay window; the client sends far fewer than 10⁶ datagrams/s, so this
  never reuses a nonce). Implemented in the Android client
  (`MediaChannel.forSession`).
* Known-answer vectors for other implementations:
  `cargo run -p veylith-session-security --example kat_vectors` (used by the
  Android JVM test `SecureProtocolTest`).

### 6. Discovery (mDNS / DNS-SD)
`veylith-host serve` registers `<COMPUTERNAME>._veylith._tcp.local` with
the Windows DNS-SD API: SRV → host.local:<control port>, TXT `proto=1`,
`fp=<first 16 hex digits of the host certificate SHA-256>` (display hint
only; trust comes from pairing). Verified 2026-12-17: a PTR query on the LAN
interface returns PTR+SRV+TXT+A. Manual IP entry remains supported.

### 7. Speed test (`SPEEDTEST`)
Client → host `SPEEDTEST {}` (with id; refused with `busy` while a session runs or
another test holds the media port). Reply `SPEEDTEST {session_id, key_b64,
media_port, steps_mbps:[10,20,40,60,80,100,150,200], step_ms:500, pace_mbps}`:
a one-off media key, used exactly as a session key (§4). The client sends
sealed HELLO (v0) from a fresh UDP socket every 200 ms until data arrives; the
host sends to the address of the first authenticated datagram.

For each step the host sends sealed datagrams of exactly 1400 bytes, paced at
the step rate (bytes counted with IPv4/UDP headers, 1428 per datagram), for
`step_ms`, then pauses 150 ms. Plaintext (v0 layout):

| type | name | body after header |
|---|---|---|
| 0x20 | SPEEDTEST | u8 step, u32 sequence within step, zero padding to 1368 bytes |
| 0x21 | SPEEDTEST_END | u8 step count n, n × u32 datagrams sent per step (repeated every 100 ms for 3 s, so it survives a queue still draining) |

A step is clean when ≤ 1 % is lost **and** the arrival rate (first to last
arrival) is ≥ 90 % of the step rate: a slower link may queue the excess and
deliver it late instead of dropping it (observed on the TV's 100 Mbit/s port).
