//! Wire format of the media channel (PROTOCOL.md, "Dev stream v0").
//!
//! Pure Rust, no I/O: message encoding/decoding, frame fragmentation and a
//! reassembler that follows the client rules (never wait for old frames,
//! after loss wait for the next IDR). The Android client has a Kotlin port of
//! the same rules; keep them in sync with PROTOCOL.md.

use std::collections::BTreeMap;

pub const MAGIC: u16 = 0x4753;
pub const VERSION: u8 = 0;
pub const DEFAULT_PORT: u16 = 48100;
/// Maximum datagram size. 1400 B UDP payload = 1428 B IPv4 packet, under the
/// 1500 B Ethernet MTU of a LAN. Was 1200; raised 2026-12-17 because a weak
/// TV client is limited by datagrams per second (measured).
pub const MAX_DATAGRAM: usize = 1400;
pub const VIDEO_HEADER_LEN: usize = 24;
pub const MAX_FRAGMENT_PAYLOAD: usize = MAX_DATAGRAM - VIDEO_HEADER_LEN;

pub const FLAG_KEYFRAME: u8 = 0x01;
pub const FLAG_PARAMETER_SETS: u8 = 0x02;
pub const CODEC_H264: u8 = 1;
pub const CODEC_HEVC: u8 = 2;

pub const AUDIO_HEADER_LEN: usize = 24;
/// AUDIO codec 0: PCM signed 16-bit little-endian, interleaved.
pub const AUDIO_CODEC_PCM_S16LE: u8 = 0;
/// One Opus packet per AUDIO datagram (48 kHz, `frames` samples per channel; PROTOCOL.md AUDIO).
pub const AUDIO_CODEC_OPUS: u8 = 1;

/// Speed test filler, host → client: u8 step, u32 seq within step, zero padding (PROTOCOL.md §7).
pub const MSG_SPEEDTEST: u8 = 0x20;
/// Speed test end, host → client: u8 step count, then u32 datagrams sent per step.
pub const MSG_SPEEDTEST_END: u8 = 0x21;

mod ty {
    pub const HELLO: u8 = 0x01;
    pub const IDR_REQUEST: u8 = 0x02;
    pub const PING: u8 = 0x03;
    pub const INPUT_GAMEPAD: u8 = 0x04;
    pub const INPUT_MOUSE: u8 = 0x05;
    pub const INPUT_KEY: u8 = 0x06;
    pub const INPUT_TEXT: u8 = 0x07;
    pub const VIDEO: u8 = 0x10;
    pub const STREAM_INFO: u8 = 0x11;
    pub const PONG: u8 = 0x12;
    pub const AUDIO: u8 = 0x13;
    pub const RUMBLE: u8 = 0x14;
    pub const HOST_STATS: u8 = 0x15;
    pub const VIDEO_FEC: u8 = 0x16;
}

/// VIDEO_FEC header: the VIDEO header plus u32 total frame length.
pub const VIDEO_FEC_HEADER_LEN: usize = VIDEO_HEADER_LEN + 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message<'a> {
    Hello { max_width: u16, max_height: u16, max_fps: u8, codecs: u8 },
    IdrRequest { last_good_frame_id: u32 },
    Ping { client_time_us: u64 },
    InputGamepad(GamepadState),
    /// Mouse for Desktop sessions (PROTOCOL.md INPUT_MOUSE).
    InputMouse(MouseInput),
    /// Keyboard for Desktop sessions (PROTOCOL.md INPUT_KEY).
    InputKey(KeyInput),
    /// Typed text (phone keyboard), Desktop sessions only (PROTOCOL.md INPUT_TEXT).
    InputText { seq: u32, text: String },
    Video(VideoFragment<'a>),
    /// Parity for one frame's VIDEO fragments (PROTOCOL.md VIDEO_FEC).
    VideoFec(FecFragment<'a>),
    StreamInfo { width: u16, height: u16, fps: u8, codec: u8, bitrate_kbps: u32 },
    Pong { client_time_us: u64, host_time_us: u64 },
    /// One audio packet (PROTOCOL.md AUDIO). `payload` is codec data; for
    /// [`AUDIO_CODEC_PCM_S16LE`] it is `frames × channels` little-endian i16.
    Audio {
        seq: u32,
        timestamp_us: u64,
        codec: u8,
        channels: u8,
        sample_rate_div100: u16,
        frames: u16,
        payload: &'a [u8],
    },
    /// Controller rumble, host → client (PROTOCOL.md RUMBLE): the game's motor strengths for one
    /// pad (0 = off). Resent every 100 ms while a motor runs; clients stop motors after 300 ms silence.
    Rumble { pad: u8, large: u8, small: u8, seq: u32 },
    /// Host-side stream statistics, host → client once per second (PROTOCOL.md HOST_STATS).
    HostStats(HostStats),
}

/// HOST_STATS body: what the PC sees over the last second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostStats {
    /// Frames the game presented (captured), × 10.
    pub game_fps_x10: u16,
    /// Frames encoded and sent, × 10.
    pub stream_fps_x10: u16,
    /// Encoder target now (lower than `max_kbps` while automatic bitrate holds it back).
    pub bitrate_kbps: u32,
    /// The bitrate the user chose (ceiling of automatic bitrate).
    pub max_kbps: u32,
    /// Video actually sent.
    pub sent_kbps: u32,
    /// Encode time per frame, average and maximum, in 0.1 ms.
    pub encode_avg_x10ms: u16,
    pub encode_max_x10ms: u16,
    /// bit0: automatic bitrate on.
    pub flags: u8,
}

pub const HOST_STATS_ADAPTIVE: u8 = 0x01;

/// Mouse buttons (INPUT_MOUSE `buttons`).
pub const MOUSE_LEFT: u8 = 0x01;
pub const MOUSE_RIGHT: u8 = 0x02;
pub const MOUSE_MIDDLE: u8 = 0x04;
pub const MOUSE_X1: u8 = 0x08;
pub const MOUSE_X2: u8 = 0x10;

/// Relative mouse movement, full button state and wheel (PROTOCOL.md INPUT_MOUSE).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseInput {
    /// Increments on every send; the host ignores older or repeated values.
    pub seq: u32,
    pub dx: i16,
    pub dy: i16,
    pub buttons: u8,
    /// Wheel in Windows units (120 = one notch; positive = away from the user / right).
    pub wheel: i16,
    pub hwheel: i16,
}

/// One key transition. `code` = Windows set-1 scan code of the physical key, plus
/// [`KEY_EXTENDED`] for E0-prefixed keys: the host's own keyboard layout turns it into a character,
/// exactly as for a keyboard plugged into the PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u16,
    pub down: bool,
}

/// [`KeyEvent::code`] flag: E0-prefixed (extended) scan code.
pub const KEY_EXTENDED: u16 = 0x100;

/// Most events a single INPUT_KEY datagram repeats, and most keys it lists as held.
pub const MAX_KEY_EVENTS: usize = 8;
pub const MAX_HELD_KEYS: usize = 16;
/// INPUT_TEXT: at most this many UTF-8 bytes per datagram.
pub const MAX_TEXT_BYTES: usize = 200;

/// Recent key events (oldest first; the last one has sequence `last_seq`, the one before
/// `last_seq - 1`, ...) plus the keys held right now (PROTOCOL.md INPUT_KEY).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyInput {
    pub last_seq: u32,
    pub events: Vec<KeyEvent>,
    pub held: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFragment<'a> {
    pub frame_id: u32,
    pub index: u16,
    pub count: u16,
    pub flags: u8,
    pub codec: u8,
    pub timestamp_us: u64,
    pub payload: &'a [u8],
}

/// One VIDEO_FEC datagram: parity `index` (0-based, < `parity_count`) is the XOR of the frame's data
/// fragments `i` with `i % parity_count == index`, each zero-padded to `payload.len()` (the frame's
/// fragment size). Losing one data fragment per group is recoverable; a burst of up to
/// `parity_count` consecutive fragments hits different groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecFragment<'a> {
    pub frame_id: u32,
    pub index: u16,
    /// Data fragments of the frame (VIDEO `count`).
    pub count: u16,
    pub parity_count: u16,
    pub flags: u8,
    pub codec: u8,
    pub timestamp_us: u64,
    /// Length of the whole access unit (gives the last data fragment's length).
    pub total_len: u32,
    pub payload: &'a [u8],
}

/// Full state of one controller (XInput layout, PROTOCOL.md INPUT_GAMEPAD).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GamepadState {
    pub pad: u8,
    pub connected: bool,
    pub seq: u32,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

pub const MAX_PADS: u8 = 4;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("datagram too short")]
    Short,
    #[error("bad magic")]
    Magic,
    #[error("unsupported version {0}")]
    Version(u8),
    #[error("unknown message type {0:#04x}")]
    UnknownType(u8),
    #[error("invalid fragment index/count")]
    BadFragment,
    #[error("pad index {0} out of range")]
    BadPad(u8),
    #[error("audio payload length does not match frames × channels")]
    BadAudio,
    #[error("text is too long or not UTF-8")]
    BadText,
    #[error("too many key events or held keys")]
    BadKeys,
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.0.len() < n {
            return Err(DecodeError::Short);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
}

pub fn decode(buf: &[u8]) -> Result<Message<'_>, DecodeError> {
    let mut r = Reader(buf);
    if r.u16()? != MAGIC {
        return Err(DecodeError::Magic);
    }
    let v = r.u8()?;
    if v != VERSION {
        return Err(DecodeError::Version(v));
    }
    Ok(match r.u8()? {
        ty::HELLO => Message::Hello { max_width: r.u16()?, max_height: r.u16()?, max_fps: r.u8()?, codecs: r.u8()? },
        ty::IDR_REQUEST => Message::IdrRequest { last_good_frame_id: r.u32()? },
        ty::PING => Message::Ping { client_time_us: r.u64()? },
        ty::INPUT_GAMEPAD => {
            let pad = r.u8()?;
            let flags = r.u8()?;
            let st = GamepadState {
                pad,
                connected: flags & 1 != 0,
                seq: r.u32()?,
                buttons: r.u16()?,
                left_trigger: r.u8()?,
                right_trigger: r.u8()?,
                lx: r.u16()? as i16,
                ly: r.u16()? as i16,
                rx: r.u16()? as i16,
                ry: r.u16()? as i16,
            };
            if pad >= MAX_PADS {
                return Err(DecodeError::BadPad(pad));
            }
            Message::InputGamepad(st)
        }
        ty::INPUT_MOUSE => Message::InputMouse(MouseInput {
            seq: r.u32()?,
            dx: r.u16()? as i16,
            dy: r.u16()? as i16,
            buttons: r.u8()?,
            wheel: r.u16()? as i16,
            hwheel: r.u16()? as i16,
        }),
        ty::INPUT_KEY => {
            let last_seq = r.u32()?;
            let n = r.u8()? as usize;
            if n > MAX_KEY_EVENTS {
                return Err(DecodeError::BadKeys);
            }
            let mut events = Vec::with_capacity(n);
            for _ in 0..n {
                events.push(KeyEvent { code: r.u16()?, down: r.u8()? & 1 != 0 });
            }
            let m = r.u8()? as usize;
            if m > MAX_HELD_KEYS {
                return Err(DecodeError::BadKeys);
            }
            let mut held = Vec::with_capacity(m);
            for _ in 0..m {
                held.push(r.u16()?);
            }
            Message::InputKey(KeyInput { last_seq, events, held })
        }
        ty::INPUT_TEXT => {
            let seq = r.u32()?;
            let n = r.u8()? as usize;
            if n > MAX_TEXT_BYTES {
                return Err(DecodeError::BadText);
            }
            let text = std::str::from_utf8(r.take(n)?).map_err(|_| DecodeError::BadText)?.to_string();
            Message::InputText { seq, text }
        }
        ty::VIDEO => {
            let frame_id = r.u32()?;
            let index = r.u16()?;
            let count = r.u16()?;
            let flags = r.u8()?;
            let codec = r.u8()?;
            let _reserved = r.u16()?;
            let timestamp_us = r.u64()?;
            if count == 0 || index >= count {
                return Err(DecodeError::BadFragment);
            }
            Message::Video(VideoFragment { frame_id, index, count, flags, codec, timestamp_us, payload: r.0 })
        }
        ty::VIDEO_FEC => {
            let frame_id = r.u32()?;
            let index = r.u16()?;
            let count = r.u16()?;
            let flags = r.u8()?;
            let codec = r.u8()?;
            let parity_count = r.u16()?;
            let timestamp_us = r.u64()?;
            let total_len = r.u32()?;
            if count == 0 || parity_count == 0 || parity_count > count || index >= parity_count || r.0.is_empty() {
                return Err(DecodeError::BadFragment);
            }
            Message::VideoFec(FecFragment { frame_id, index, count, parity_count, flags, codec, timestamp_us, total_len, payload: r.0 })
        }
        ty::STREAM_INFO => Message::StreamInfo {
            width: r.u16()?,
            height: r.u16()?,
            fps: r.u8()?,
            codec: r.u8()?,
            bitrate_kbps: r.u32()?,
        },
        ty::PONG => Message::Pong { client_time_us: r.u64()?, host_time_us: r.u64()? },
        ty::RUMBLE => Message::Rumble { pad: r.u8()?, large: r.u8()?, small: r.u8()?, seq: r.u32()? },
        ty::HOST_STATS => Message::HostStats(HostStats {
            game_fps_x10: r.u16()?,
            stream_fps_x10: r.u16()?,
            bitrate_kbps: r.u32()?,
            max_kbps: r.u32()?,
            sent_kbps: r.u32()?,
            encode_avg_x10ms: r.u16()?,
            encode_max_x10ms: r.u16()?,
            flags: r.u8()?,
        }),
        ty::AUDIO => {
            let seq = r.u32()?;
            let timestamp_us = r.u64()?;
            let codec = r.u8()?;
            let channels = r.u8()?;
            let sample_rate_div100 = r.u16()?;
            let frames = r.u16()?;
            let _reserved = r.u16()?;
            if codec == AUDIO_CODEC_PCM_S16LE && r.0.len() != frames as usize * channels as usize * 2 {
                return Err(DecodeError::BadAudio);
            }
            Message::Audio { seq, timestamp_us, codec, channels, sample_rate_div100, frames, payload: r.0 }
        }
        t => return Err(DecodeError::UnknownType(t)),
    })
}

fn header(out: &mut Vec<u8>, t: u8) {
    out.extend_from_slice(&MAGIC.to_be_bytes());
    out.push(VERSION);
    out.push(t);
}

pub fn encode(msg: &Message<'_>, out: &mut Vec<u8>) {
    out.clear();
    match msg {
        Message::Hello { max_width, max_height, max_fps, codecs } => {
            header(out, ty::HELLO);
            out.extend_from_slice(&max_width.to_be_bytes());
            out.extend_from_slice(&max_height.to_be_bytes());
            out.push(*max_fps);
            out.push(*codecs);
        }
        Message::IdrRequest { last_good_frame_id } => {
            header(out, ty::IDR_REQUEST);
            out.extend_from_slice(&last_good_frame_id.to_be_bytes());
        }
        Message::Ping { client_time_us } => {
            header(out, ty::PING);
            out.extend_from_slice(&client_time_us.to_be_bytes());
        }
        Message::InputGamepad(g) => {
            header(out, ty::INPUT_GAMEPAD);
            out.push(g.pad);
            out.push(g.connected as u8);
            out.extend_from_slice(&g.seq.to_be_bytes());
            out.extend_from_slice(&g.buttons.to_be_bytes());
            out.push(g.left_trigger);
            out.push(g.right_trigger);
            for v in [g.lx, g.ly, g.rx, g.ry] {
                out.extend_from_slice(&v.to_be_bytes());
            }
        }
        Message::InputMouse(m) => {
            header(out, ty::INPUT_MOUSE);
            out.extend_from_slice(&m.seq.to_be_bytes());
            out.extend_from_slice(&m.dx.to_be_bytes());
            out.extend_from_slice(&m.dy.to_be_bytes());
            out.push(m.buttons);
            out.extend_from_slice(&m.wheel.to_be_bytes());
            out.extend_from_slice(&m.hwheel.to_be_bytes());
        }
        Message::InputKey(k) => {
            header(out, ty::INPUT_KEY);
            out.extend_from_slice(&k.last_seq.to_be_bytes());
            let events = &k.events[k.events.len().saturating_sub(MAX_KEY_EVENTS)..];
            out.push(events.len() as u8);
            for e in events {
                out.extend_from_slice(&e.code.to_be_bytes());
                out.push(e.down as u8);
            }
            let held = &k.held[..k.held.len().min(MAX_HELD_KEYS)];
            out.push(held.len() as u8);
            for vk in held {
                out.extend_from_slice(&vk.to_be_bytes());
            }
        }
        Message::InputText { seq, text } => {
            header(out, ty::INPUT_TEXT);
            out.extend_from_slice(&seq.to_be_bytes());
            // Cut at a character boundary within the limit.
            let mut n = text.len().min(MAX_TEXT_BYTES);
            while !text.is_char_boundary(n) {
                n -= 1;
            }
            out.push(n as u8);
            out.extend_from_slice(&text.as_bytes()[..n]);
        }
        Message::Video(f) => {
            header(out, ty::VIDEO);
            out.extend_from_slice(&f.frame_id.to_be_bytes());
            out.extend_from_slice(&f.index.to_be_bytes());
            out.extend_from_slice(&f.count.to_be_bytes());
            out.push(f.flags);
            out.push(f.codec);
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(&f.timestamp_us.to_be_bytes());
            out.extend_from_slice(f.payload);
        }
        Message::VideoFec(f) => {
            header(out, ty::VIDEO_FEC);
            out.extend_from_slice(&f.frame_id.to_be_bytes());
            out.extend_from_slice(&f.index.to_be_bytes());
            out.extend_from_slice(&f.count.to_be_bytes());
            out.push(f.flags);
            out.push(f.codec);
            out.extend_from_slice(&f.parity_count.to_be_bytes());
            out.extend_from_slice(&f.timestamp_us.to_be_bytes());
            out.extend_from_slice(&f.total_len.to_be_bytes());
            out.extend_from_slice(f.payload);
        }
        Message::Rumble { pad, large, small, seq } => {
            header(out, ty::RUMBLE);
            out.extend_from_slice(&[*pad, *large, *small]);
            out.extend_from_slice(&seq.to_be_bytes());
        }
        Message::HostStats(s) => {
            header(out, ty::HOST_STATS);
            out.extend_from_slice(&s.game_fps_x10.to_be_bytes());
            out.extend_from_slice(&s.stream_fps_x10.to_be_bytes());
            out.extend_from_slice(&s.bitrate_kbps.to_be_bytes());
            out.extend_from_slice(&s.max_kbps.to_be_bytes());
            out.extend_from_slice(&s.sent_kbps.to_be_bytes());
            out.extend_from_slice(&s.encode_avg_x10ms.to_be_bytes());
            out.extend_from_slice(&s.encode_max_x10ms.to_be_bytes());
            out.push(s.flags);
        }
        Message::StreamInfo { width, height, fps, codec, bitrate_kbps } => {
            header(out, ty::STREAM_INFO);
            out.extend_from_slice(&width.to_be_bytes());
            out.extend_from_slice(&height.to_be_bytes());
            out.push(*fps);
            out.push(*codec);
            out.extend_from_slice(&bitrate_kbps.to_be_bytes());
        }
        Message::Pong { client_time_us, host_time_us } => {
            header(out, ty::PONG);
            out.extend_from_slice(&client_time_us.to_be_bytes());
            out.extend_from_slice(&host_time_us.to_be_bytes());
        }
        Message::Audio { seq, timestamp_us, codec, channels, sample_rate_div100, frames, payload } => {
            header(out, ty::AUDIO);
            out.extend_from_slice(&seq.to_be_bytes());
            out.extend_from_slice(&timestamp_us.to_be_bytes());
            out.push(*codec);
            out.push(*channels);
            out.extend_from_slice(&sample_rate_div100.to_be_bytes());
            out.extend_from_slice(&frames.to_be_bytes());
            out.extend_from_slice(&0u16.to_be_bytes());
            out.extend_from_slice(payload);
        }
    }
}

/// Serialises interleaved PCM samples as the little-endian AUDIO payload.
pub fn pcm_s16le_bytes(samples: &[i16], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
}

/// Reads a little-endian PCM AUDIO payload back into samples.
pub fn pcm_s16le_samples(payload: &[u8]) -> impl Iterator<Item = i16> + '_ {
    payload.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b))
}

/// Splits one access unit into VIDEO datagrams, calling `send` for each.
pub fn fragment_frame(
    frame_id: u32,
    flags: u8,
    codec: u8,
    timestamp_us: u64,
    data: &[u8],
    scratch: &mut Vec<u8>,
    send: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<u16> {
    fragment_frame_max(MAX_FRAGMENT_PAYLOAD, frame_id, flags, codec, timestamp_us, data, scratch, send)
}

/// [`fragment_frame`] with a smaller fragment payload, e.g. when every
/// datagram is later sealed (PROTOCOL.md v1 §4: 32 bytes of overhead).
#[allow(clippy::too_many_arguments)]
pub fn fragment_frame_max(
    max_payload: usize,
    frame_id: u32,
    flags: u8,
    codec: u8,
    timestamp_us: u64,
    data: &[u8],
    scratch: &mut Vec<u8>,
    mut send: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<u16> {
    let max_payload = max_payload.clamp(1, MAX_FRAGMENT_PAYLOAD);
    let chunks: Vec<&[u8]> = if data.is_empty() { vec![&[][..]] } else { data.chunks(max_payload).collect() };
    let count = u16::try_from(chunks.len())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "frame too large"))?;
    for (i, payload) in chunks.into_iter().enumerate() {
        let frag = VideoFragment { frame_id, index: i as u16, count, flags, codec, timestamp_us, payload };
        encode(&Message::Video(frag), scratch);
        send(scratch)?;
    }
    Ok(count)
}

/// Parity datagrams for a frame split by [`fragment_frame_max`] with `max_payload`: `percent` of the
/// data fragment count (rounded up, at least 1, at most the count). Call after sending the data.
#[allow(clippy::too_many_arguments)]
pub fn send_frame_fec(
    max_payload: usize,
    percent: u32,
    frame_id: u32,
    flags: u8,
    codec: u8,
    timestamp_us: u64,
    data: &[u8],
    scratch: &mut Vec<u8>,
    mut send: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<u16> {
    let max_payload = max_payload.clamp(1, MAX_FRAGMENT_PAYLOAD);
    let chunks: Vec<&[u8]> = if data.is_empty() { vec![&[][..]] } else { data.chunks(max_payload).collect() };
    let n = chunks.len();
    if percent == 0 || n > u16::MAX as usize {
        return Ok(0);
    }
    let p = (n * percent as usize).div_ceil(100).clamp(1, n);
    let len = chunks[0].len().max(1);
    let mut parity = vec![0u8; len];
    for j in 0..p {
        parity.iter_mut().for_each(|b| *b = 0);
        for c in chunks.iter().skip(j).step_by(p) {
            for (a, b) in parity.iter_mut().zip(c.iter()) {
                *a ^= b;
            }
        }
        let f = FecFragment {
            frame_id,
            index: j as u16,
            count: n as u16,
            parity_count: p as u16,
            flags,
            codec,
            timestamp_us,
            total_len: data.len() as u32,
            payload: &parity,
        };
        encode(&Message::VideoFec(f), scratch);
        send(scratch)?;
    }
    Ok(p as u16)
}

/// A fully reassembled frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame_id: u32,
    pub keyframe: bool,
    pub timestamp_us: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReassemblyStats {
    pub frames_complete: u64,
    pub frames_dropped: u64,
    pub fragments_ignored: u64,
    /// Data fragments rebuilt from VIDEO_FEC parity.
    pub fragments_recovered: u64,
}

struct Partial {
    count: u16,
    received: u16,
    flags: u8,
    timestamp_us: u64,
    parts: Vec<Option<Vec<u8>>>,
    /// VIDEO_FEC parity (empty until the first one arrives) and the frame length it carries.
    parity: Vec<Option<Vec<u8>>>,
    total_len: Option<u32>,
}

impl Partial {
    fn new(count: u16, flags: u8, timestamp_us: u64) -> Self {
        Self { count, received: 0, flags, timestamp_us, parts: vec![None; count as usize], parity: Vec::new(), total_len: None }
    }

    /// Rebuilds missing data fragments where a parity group lacks exactly one. Returns how many.
    fn recover(&mut self) -> u64 {
        let (Some(total), p) = (self.total_len, self.parity.len()) else { return 0 };
        let mut n = 0;
        for j in 0..p {
            let Some(par) = self.parity[j].as_ref() else { continue };
            let missing: Vec<usize> = (j..self.count as usize).step_by(p).filter(|&i| self.parts[i].is_none()).collect();
            if missing.len() != 1 {
                continue;
            }
            let m = missing[0];
            let len = par.len();
            let mut rec = par.clone();
            for i in (j..self.count as usize).step_by(p).filter(|&i| i != m) {
                for (a, b) in rec.iter_mut().zip(self.parts[i].as_ref().unwrap().iter()) {
                    *a ^= b;
                }
            }
            let want = if m + 1 == self.count as usize { (total as usize).saturating_sub(m * len) } else { len };
            rec.truncate(want.min(len));
            self.parts[m] = Some(rec);
            self.received += 1;
            n += 1;
        }
        n
    }
}

/// Reassembles frames following PROTOCOL.md client rules.
pub struct Reassembler {
    partial: BTreeMap<u32, Partial>,
    /// Highest frame id delivered (or dropped); older fragments are ignored.
    last_done: Option<u32>,
    waiting_for_idr: bool,
    pub stats: ReassemblyStats,
}

/// `a` is newer than `b` in wrapping u32 sequence space.
pub fn seq_newer(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000_0000
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Reassembler {
    pub fn new() -> Self {
        Self { partial: BTreeMap::new(), last_done: None, waiting_for_idr: true, stats: ReassemblyStats::default() }
    }

    /// True while frames are being discarded until the next IDR; the client
    /// should send IDR_REQUEST (rate limited) while this holds.
    pub fn waiting_for_idr(&self) -> bool {
        self.waiting_for_idr
    }

    pub fn last_good_frame(&self) -> u32 {
        self.last_done.unwrap_or(0)
    }

    /// Feeds one VIDEO_FEC datagram; returns a frame if it completed one (rebuilt fragments).
    pub fn push_fec(&mut self, f: &FecFragment<'_>) -> Option<Frame> {
        if self.last_done.is_some_and(|d| !seq_newer(f.frame_id, d)) {
            return None;
        }
        let p = self.partial.entry(f.frame_id).or_insert_with(|| Partial::new(f.count, f.flags, f.timestamp_us));
        if p.count != f.count {
            self.stats.fragments_ignored += 1;
            return None;
        }
        if p.parity.is_empty() {
            p.parity = vec![None; f.parity_count as usize];
        }
        if p.parity.len() != f.parity_count as usize || p.parity[f.index as usize].is_some() {
            return None;
        }
        p.parity[f.index as usize] = Some(f.payload.to_vec());
        p.total_len = Some(f.total_len);
        self.stats.fragments_recovered += p.recover();
        if p.received < p.count {
            return None;
        }
        self.complete(f.frame_id)
    }

    /// Feeds one fragment; returns a frame ready to decode, if any.
    pub fn push(&mut self, f: &VideoFragment<'_>) -> Option<Frame> {
        if self.last_done.is_some_and(|d| !seq_newer(f.frame_id, d)) {
            self.stats.fragments_ignored += 1;
            return None;
        }
        let p = self.partial.entry(f.frame_id).or_insert_with(|| Partial::new(f.count, f.flags, f.timestamp_us));
        if p.count != f.count || p.parts[f.index as usize].is_some() {
            self.stats.fragments_ignored += 1;
            return None;
        }
        p.parts[f.index as usize] = Some(f.payload.to_vec());
        p.received += 1;
        if p.received < p.count {
            self.stats.fragments_recovered += p.recover();
            if p.received < p.count {
                return None;
            }
        }
        self.complete(f.frame_id)
    }

    fn complete(&mut self, frame_id: u32) -> Option<Frame> {
        let p = self.partial.remove(&frame_id).expect("present");
        // Drop every older incomplete frame (never wait for old frames).
        let older: Vec<u32> = self.partial.keys().copied().filter(|&id| seq_newer(frame_id, id)).collect();
        for id in &older {
            self.partial.remove(id);
        }
        let gap = match self.last_done {
            Some(d) => frame_id.wrapping_sub(d) != 1,
            None => false,
        };
        let lost = !older.is_empty() || gap;
        if lost {
            self.stats.frames_dropped += older.len().max(1) as u64;
            self.waiting_for_idr = true;
        }
        self.last_done = Some(frame_id);

        let keyframe = p.flags & FLAG_KEYFRAME != 0;
        if self.waiting_for_idr && !keyframe {
            self.stats.frames_dropped += 1;
            return None;
        }
        self.waiting_for_idr = false;
        self.stats.frames_complete += 1;
        let data = p.parts.into_iter().flatten().flatten().collect();
        Some(Frame { frame_id, keyframe, timestamp_us: p.timestamp_us, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Data + parity datagrams of one frame (fragment size `max`, `pct` % parity).
    fn frags_fec(id: u32, flags: u8, data: &[u8], max: usize, pct: u32) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let (mut d, mut p, mut s) = (Vec::new(), Vec::new(), Vec::new());
        fragment_frame_max(max, id, flags, CODEC_H264, 42, data, &mut s, |x| {
            d.push(x.to_vec());
            Ok(())
        })
        .unwrap();
        send_frame_fec(max, pct, id, flags, CODEC_H264, 42, data, &mut s, |x| {
            p.push(x.to_vec());
            Ok(())
        })
        .unwrap();
        (d, p)
    }

    fn feed_any(r: &mut Reassembler, d: &[u8]) -> Option<Frame> {
        match decode(d).unwrap() {
            Message::Video(f) => r.push(&f),
            Message::VideoFec(f) => r.push_fec(&f),
            _ => panic!(),
        }
    }

    #[test]
    fn fec_roundtrip_and_validation() {
        let (_, p) = frags_fec(9, FLAG_KEYFRAME, &[1, 2, 3, 4, 5], 2, 50);
        assert_eq!(p.len(), 2, "3 data fragments, 50 % -> 2 parity");
        match decode(&p[1]).unwrap() {
            Message::VideoFec(f) => {
                assert_eq!((f.frame_id, f.index, f.count, f.parity_count, f.total_len), (9, 1, 3, 2, 5));
                assert_eq!(f.payload, &[3, 4], "parity 1 = fragment 1 alone");
            }
            _ => panic!(),
        }
        let mut bad = p[0].clone();
        // index (bytes 8..10) = 5 >= parity_count 2
        bad[8] = 0;
        bad[9] = 5;
        assert_eq!(decode(&bad), Err(DecodeError::BadFragment));
    }

    #[test]
    fn fec_rebuilds_one_lost_fragment_per_group_including_the_last() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 7) as u8).collect();
        for lost in [0usize, 3, 7] {
            let (d, p) = frags_fec(1, FLAG_KEYFRAME, &data, 1000, 10); // 10 data, 1 parity
            assert_eq!((d.len(), p.len()), (10, 1));
            let mut r = Reassembler::new();
            let mut out = None;
            for (i, x) in d.iter().enumerate() {
                if i != lost {
                    out = out.or(feed_any(&mut r, x));
                }
            }
            assert!(out.is_none(), "incomplete without parity");
            let f = feed_any(&mut r, &p[0]).expect("rebuilt");
            assert_eq!(f.data, data, "lost {lost}");
            assert_eq!(r.stats.fragments_recovered, 1);
        }
        // Last fragment shorter than the others.
        let data: Vec<u8> = (0..2500u32).map(|i| i as u8).collect();
        let (d, p) = frags_fec(2, FLAG_KEYFRAME, &data, 1000, 50);
        let mut r = Reassembler::new();
        assert!(feed_any(&mut r, &d[0]).is_none());
        assert!(feed_any(&mut r, &d[1]).is_none());
        for x in &p {
            if let Some(f) = feed_any(&mut r, x) {
                assert_eq!(f.data, data);
                return;
            }
        }
        panic!("last fragment not rebuilt");
    }

    #[test]
    fn fec_survives_a_burst_up_to_the_parity_count() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i ^ (i >> 3)) as u8).collect();
        let (d, p) = frags_fec(5, FLAG_KEYFRAME, &data, 1000, 20); // 20 data, 4 parity
        assert_eq!(p.len(), 4);
        let mut r = Reassembler::new();
        let mut out = None;
        for (i, x) in d.iter().enumerate() {
            if !(6..10).contains(&i) {
                out = out.or(feed_any(&mut r, x)); // 4 consecutive lost
            }
        }
        for x in &p {
            out = out.or(feed_any(&mut r, x));
        }
        assert_eq!(out.expect("rebuilt").data, data);
        // Two losses in one group cannot be rebuilt.
        let mut r = Reassembler::new();
        let mut out = None;
        for (i, x) in d.iter().enumerate() {
            if i != 1 && i != 5 {
                out = out.or(feed_any(&mut r, x));
            }
        }
        for x in &p {
            out = out.or(feed_any(&mut r, x));
        }
        assert!(out.is_none());
    }

    #[test]
    fn fec_single_fragment_frame_and_late_parity() {
        let (d, p) = frags_fec(3, FLAG_KEYFRAME, b"tiny", 1000, 10);
        assert_eq!((d.len(), p.len()), (1, 1));
        let mut r = Reassembler::new();
        assert_eq!(feed_any(&mut r, &p[0]).expect("parity alone").data, b"tiny");
        assert!(feed_any(&mut r, &d[0]).is_none(), "late data ignored");
        let (d, p) = frags_fec(4, 0, b"next", 1000, 10);
        assert!(feed_any(&mut r, &d[0]).is_some());
        assert!(feed_any(&mut r, &p[0]).is_none(), "late parity ignored");
    }

    fn frags(id: u32, flags: u8, data: &[u8]) -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        let mut s = Vec::new();
        fragment_frame(id, flags, CODEC_H264, 42, data, &mut s, |d| {
            v.push(d.to_vec());
            Ok(())
        })
        .unwrap();
        v
    }

    fn feed(r: &mut Reassembler, d: &[u8]) -> Option<Frame> {
        match decode(d).unwrap() {
            Message::Video(f) => r.push(&f),
            _ => panic!(),
        }
    }

    #[test]
    fn roundtrip_control_messages() {
        let mut b = Vec::new();
        for m in [
            Message::Hello { max_width: 1920, max_height: 1080, max_fps: 60, codecs: 1 },
            Message::IdrRequest { last_good_frame_id: 7 },
            Message::Ping { client_time_us: 123456789 },
            Message::InputGamepad(GamepadState {
                pad: 3, connected: true, seq: 0xdead_beef, buttons: 0x9001, left_trigger: 255,
                right_trigger: 1, lx: -32768, ly: 32767, rx: -1, ry: 0,
            }),
            Message::StreamInfo { width: 1920, height: 1080, fps: 60, codec: 1, bitrate_kbps: 20000 },
            Message::Pong { client_time_us: 1, host_time_us: 2 },
        ] {
            encode(&m, &mut b);
            assert_eq!(decode(&b).unwrap(), m);
        }
        encode(&Message::Hello { max_width: 0x0102, max_height: 0, max_fps: 0, codecs: 0 }, &mut b);
        assert_eq!(&b[..6], &[0x47, 0x53, 0, 1, 0x01, 0x02], "big-endian header and fields");
    }

    #[test]
    fn gamepad_layout_is_22_bytes_big_endian() {
        let mut b = Vec::new();
        let g = GamepadState { pad: 1, connected: true, seq: 2, buttons: 0x1000, left_trigger: 3, right_trigger: 4, lx: -2, ly: 5, rx: 6, ry: 7 };
        encode(&Message::InputGamepad(g), &mut b);
        assert_eq!(b, vec![0x47, 0x53, 0, 4, 1, 1, 0, 0, 0, 2, 0x10, 0, 3, 4, 0xff, 0xfe, 0, 5, 0, 6, 0, 7]);
        b[4] = 4;
        assert_eq!(decode(&b), Err(DecodeError::BadPad(4)));
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(decode(&[0x47]), Err(DecodeError::Short));
        assert_eq!(decode(&[0, 0, 0, 1]), Err(DecodeError::Magic));
        assert_eq!(decode(&[0x47, 0x53, 9, 1]), Err(DecodeError::Version(9)));
        assert_eq!(decode(&[0x47, 0x53, 0, 0x77]), Err(DecodeError::UnknownType(0x77)));
        let mut d = frags(1, 0, b"x")[0].clone();
        d[10] = 0; // count = 0
        d[11] = 0;
        assert_eq!(decode(&d), Err(DecodeError::BadFragment));
    }

    #[test]
    fn fragments_respect_mtu_and_reassemble_out_of_order() {
        let data: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
        let mut v = frags(0, FLAG_KEYFRAME, &data);
        assert!(v.iter().all(|d| d.len() <= MAX_DATAGRAM));
        v.reverse();
        let mut r = Reassembler::new();
        let mut out = None;
        for d in &v {
            out = out.or(feed(&mut r, d));
        }
        assert_eq!(out.unwrap().data, data);
    }

    #[test]
    fn waits_for_idr_at_start_and_after_loss() {
        let mut r = Reassembler::new();
        assert!(feed(&mut r, &frags(0, 0, b"p")[0]).is_none(), "P frame before first IDR is dropped");
        assert!(feed(&mut r, &frags(1, FLAG_KEYFRAME, b"i")[0]).is_some());
        assert!(feed(&mut r, &frags(2, 0, b"p")[0]).is_some());
        // frame 3 lost entirely; frame 4 completes → gap → wait for IDR
        assert!(feed(&mut r, &frags(4, 0, b"p")[0]).is_none());
        assert!(r.waiting_for_idr());
        assert!(feed(&mut r, &frags(5, 0, b"p")[0]).is_none());
        assert!(feed(&mut r, &frags(6, FLAG_KEYFRAME, b"i")[0]).is_some());
        assert!(!r.waiting_for_idr());
    }

    #[test]
    fn newer_complete_frame_drops_older_incomplete() {
        let mut r = Reassembler::new();
        feed(&mut r, &frags(0, FLAG_KEYFRAME, b"i")[0]).unwrap();
        let big = vec![1u8; 3000];
        let f1 = frags(1, 0, &big);
        feed(&mut r, &f1[0]); // incomplete
        assert!(feed(&mut r, &frags(2, 0, b"p")[0]).is_none(), "older incomplete → loss → wait IDR");
        assert!(r.waiting_for_idr());
        // late fragment of frame 1 is ignored
        assert!(feed(&mut r, &f1[1]).is_none());
        assert_eq!(r.stats.fragments_ignored, 1);
    }

    #[test]
    fn audio_layout_is_big_endian_header_le_payload() {
        let mut payload = Vec::new();
        pcm_s16le_bytes(&[0x0102, -2], &mut payload);
        assert_eq!(payload, vec![0x02, 0x01, 0xfe, 0xff], "PCM payload is little-endian");
        let m = Message::Audio {
            seq: 0x0a0b_0c0d,
            timestamp_us: 0x0102_0304_0506_0708,
            codec: AUDIO_CODEC_PCM_S16LE,
            channels: 2,
            sample_rate_div100: 480,
            frames: 1,
            payload: &payload,
        };
        let mut b = Vec::new();
        encode(&m, &mut b);
        assert_eq!(
            b,
            vec![
                0x47, 0x53, 0, 0x13, // magic, version, type
                0x0a, 0x0b, 0x0c, 0x0d, // seq
                1, 2, 3, 4, 5, 6, 7, 8, // timestamp
                0, 2, 0x01, 0xe0, // codec, channels, 480
                0, 1, 0, 0, // frames, reserved
                0x02, 0x01, 0xfe, 0xff,
            ]
        );
        assert_eq!(b.len(), AUDIO_HEADER_LEN + 4);
        assert_eq!(decode(&b).unwrap(), m);
    }

    #[test]
    fn audio_5ms_stereo_roundtrip_fits_datagram() {
        let samples: Vec<i16> = (0..480).map(|i| (i as i16).wrapping_mul(137).wrapping_sub(30000)).collect();
        let mut payload = Vec::new();
        pcm_s16le_bytes(&samples, &mut payload);
        let m = Message::Audio {
            seq: u32::MAX,
            timestamp_us: 123_456_789,
            codec: AUDIO_CODEC_PCM_S16LE,
            channels: 2,
            sample_rate_div100: 480,
            frames: 240,
            payload: &payload,
        };
        let mut b = Vec::new();
        encode(&m, &mut b);
        assert_eq!(b.len(), AUDIO_HEADER_LEN + 960);
        assert!(b.len() <= MAX_DATAGRAM);
        let d = decode(&b).unwrap();
        assert_eq!(d, m);
        let Message::Audio { payload, .. } = d else { panic!() };
        assert_eq!(pcm_s16le_samples(payload).collect::<Vec<_>>(), samples);
        // Truncated or padded PCM payloads are rejected.
        assert_eq!(decode(&b[..b.len() - 2]), Err(DecodeError::BadAudio));
        b.extend_from_slice(&[0, 0]);
        assert_eq!(decode(&b), Err(DecodeError::BadAudio));
        assert_eq!(decode(&b[..AUDIO_HEADER_LEN - 1]), Err(DecodeError::Short));
    }

    #[test]
    fn frame_id_wraparound() {
        let mut r = Reassembler::new();
        assert!(feed(&mut r, &frags(u32::MAX, FLAG_KEYFRAME, b"i")[0]).is_some());
        assert!(feed(&mut r, &frags(0, 0, b"p")[0]).is_some());
        assert!(seq_newer(0, u32::MAX));
        assert!(!seq_newer(u32::MAX, 0));
    }

    #[test]
    fn mouse_and_key_roundtrip() {
        let mut buf = Vec::new();
        let m = MouseInput { seq: 7, dx: -12, dy: 300, buttons: MOUSE_LEFT | MOUSE_X2, wheel: -120, hwheel: 120 };
        let rumble = Message::Rumble { pad: 1, large: 200, small: 30, seq: 77 };
        encode(&rumble, &mut buf);
        assert_eq!(buf.len(), 4 + 7);
        assert_eq!(decode(&buf).unwrap(), rumble);
        let t = Message::InputText { seq: 9, text: "Hyvää päivää €".into() };
        encode(&t, &mut buf);
        assert_eq!(decode(&buf).unwrap(), t);
        let mut bad = buf.clone();
        let last = bad.len() - 1;
        bad[last] = 0xFF; // broken UTF-8
        assert_eq!(decode(&bad), Err(DecodeError::BadText));
        let hs = Message::HostStats(HostStats {
            game_fps_x10: 412, stream_fps_x10: 600, bitrate_kbps: 14_000, max_kbps: 20_000, sent_kbps: 13_500,
            encode_avg_x10ms: 41, encode_max_x10ms: 97, flags: HOST_STATS_ADAPTIVE,
        });
        encode(&hs, &mut buf);
        assert_eq!(buf.len(), 4 + 21);
        assert_eq!(decode(&buf).unwrap(), hs);
        encode(&Message::InputMouse(m), &mut buf);
        assert_eq!(buf.len(), 4 + 13);
        assert_eq!(decode(&buf).unwrap(), Message::InputMouse(m));

        let k = KeyInput {
            last_seq: 42,
            events: vec![KeyEvent { code: 0x1E, down: true }, KeyEvent { code: 0x1E, down: false }],
            held: vec![0x10],
        };
        encode(&Message::InputKey(k.clone()), &mut buf);
        assert_eq!(decode(&buf).unwrap(), Message::InputKey(k));
    }

    #[test]
    fn key_limits() {
        let mut buf = Vec::new();
        // Encoding keeps only the newest MAX_KEY_EVENTS events.
        let events: Vec<_> = (0..12).map(|i| KeyEvent { code: 0x02 + i, down: true }).collect();
        encode(&Message::InputKey(KeyInput { last_seq: 100, events, held: vec![] }), &mut buf);
        match decode(&buf).unwrap() {
            Message::InputKey(k) => {
                assert_eq!(k.events.len(), MAX_KEY_EVENTS);
                assert_eq!(k.events.last().unwrap().code, 0x02 + 11);
            }
            other => panic!("{other:?}"),
        }
        // A forged count is refused.
        let mut bad = buf.clone();
        bad[8] = 200;
        assert_eq!(decode(&bad), Err(DecodeError::BadKeys));
    }
}
