//! Control-channel framing and typed messages (PROTOCOL.md v1 §1–§3).
//!
//! Frame = `u32 length (big-endian)` + UTF-8 JSON object, length ≤ 1 MiB
//! ([`MAX_FRAME_LEN`]). The object carries `"type"` (upper-case name) and,
//! for requests and their replies, `"id"` (u64) which replies echo.
//!
//! Decoding is direction-aware ([`Sender`]): `LIBRARY`, `ARTWORK` and
//! `PAIR_REQUEST` have different bodies as request (client → host) and reply
//! (host → client), and a message type the sender may not send is rejected.
//! Decoding never panics; every failure is a [`DecodeError`] that knows the
//! request id (when it could be read) so the host can answer with `ERROR`.
//!
//! Binary fields are standard padded base64 strings (`c`, `n`, `key_b64`,
//! `data_b64`). Unknown JSON fields are ignored (forward compatibility);
//! unknown message types are errors.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Maximum JSON payload length of one frame (1 MiB). Artwork must fit after
/// base64 expansion, i.e. ≤ ~768 KiB of image bytes.
pub const MAX_FRAME_LEN: usize = 1 << 20;

/// Who sent a frame; selects the message table used for decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    Client,
    Host,
}

// ---------------------------------------------------------------- bodies

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub client_name: String,
    #[serde(default)]
    pub codecs: Vec<String>,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    #[serde(default)]
    pub audio: Vec<String>,
    /// Optional media features this client handles, e.g. "fec" (VIDEO_FEC parity). Absent from older clients.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// HELLO `features` entry: the client rebuilds lost video fragments from VIDEO_FEC parity.
pub const FEATURE_FEC: &str = "fec";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloOk {
    pub host_name: String,
    pub protocol: u32,
    /// MAC address of the host's network adapter this connection uses ("aa:bb:cc:dd:ee:ff"), so the
    /// client can wake the PC with Wake-on-LAN later. Absent from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// The host's Tailscale IPv4 address, if Tailscale runs on it, so a client paired on the home
    /// network can reach the same PC (same pinned key) over Tailscale. Absent from older hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<String>,
    /// Optional messages this host understands, e.g. "client_stats" (CLIENT_STATS). Clients send
    /// such messages only when listed. Absent from older hosts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// HELLO_OK `features` entry: the host accepts CLIENT_STATS.
pub const FEATURE_CLIENT_STATS: &str = "client_stats";

/// `CLIENT_STATS` (client → host, no id, no reply): what the client measured over the last report
/// window (~2 s) of the running session, shown in the host dashboard and logged. Absent fields
/// were not measured by that client. Times in µs, rates ×10.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClientStats {
    /// Complete frames received per second ×10.
    pub received_fps_x10: u32,
    /// Frames put on screen per second ×10 (decoded, or drawn where the client draws itself).
    pub shown_fps_x10: u32,
    /// Video data received, kbit/s.
    pub received_kbps: u32,
    /// Frames lost (incomplete or dropped) in the window.
    pub lost_frames: u32,
    /// Keyframe requests sent in the window.
    pub idr_requests: u32,
    /// Decode time, average and maximum in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_avg_us: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_max_us: Option<u32>,
    /// Last datagram of a frame → on screen (as far as the client can tell), average in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_delay_avg_us: Option<u32>,
    /// Media round trip (PING → PONG), latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_us: Option<u32>,
    /// Audio waiting in the client's buffer, and underruns in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_buffer_us: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_underruns: Option<u32>,
    /// Decoder name and video output ("direct", "graphics", "yuv", "d3d11"...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameInfo {
    pub id: String,
    pub title: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<u64>,
    #[serde(default)]
    pub has_cover: bool,
    #[serde(default)]
    pub has_hero: bool,
    #[serde(default)]
    pub has_logo: bool,
    /// Artwork version: changes when the host's artwork for this entry changes (clients key their
    /// artwork caches on it). Absent from older hosts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub art_rev: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Library {
    pub games: Vec<GameInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArtworkKind {
    Cover,
    Hero,
    Logo,
    Header,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtworkRequest {
    pub game_id: String,
    pub kind: ArtworkKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artwork {
    pub game_id: String,
    pub kind: ArtworkKind,
    pub mime: String,
    pub data_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    pub game_id: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Where the session's sound plays: "tv" (client only: muted on the PC), "pc" (PC only: not
    /// streamed) or "both". Absent (older clients) = "both".
    #[serde(default = "default_audio")]
    pub audio: String,
    /// Automatic bitrate: `bitrate_kbps` is the ceiling and the host lowers it while frames are lost.
    /// Absent (older clients) = off.
    #[serde(default)]
    pub adaptive_bitrate: bool,
}

/// `ADJUST` (client → host): change the running session's stream without restarting the game.
/// Absent fields stay as they are.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Adjust {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    /// "tv", "pc" or "both", as in LAUNCH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    /// Desktop sessions: show monitor number `monitor` (0-based, in the order SESSION's `monitors`
    /// counts them: left to right as arranged in Windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<u8>,
}

/// `POWER` (client → host): turn the PC off, restart it or put it to sleep. `action` is
/// "shutdown", "restart" or "sleep".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Power {
    pub action: String,
}

fn default_audio() -> String {
    "both".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    Idle,
    PreparingDisplay,
    LaunchingGame,
    Streaming,
    Reconnecting,
    Stopping,
    Error,
}

/// `SESSION`: reply to `LAUNCH`/`STOP` and unsolicited state push.
/// Media fields are present once the media channel exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub state: SessionState,
    /// Session id carried in every sealed media datagram header
    /// (PROTOCOL.md v1 §4). Not listed in the §3 table; added here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Desktop sessions: how many monitors the PC has (left to right) and which one is streamed (0-based).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitors: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<u8>,
}

impl Session {
    pub fn state(state: SessionState) -> Self {
        Self {
            state,
            session_id: None,
            media_port: None,
            key_b64: None,
            codec: None,
            width: None,
            height: None,
            fps: None,
            error: None,
            monitors: None,
            monitor: None,
        }
    }
}

/// Reply to `SPEEDTEST`: the host sends sealed SPEEDTEST datagrams (PROTOCOL.md) to the client's media
/// address at each rate in `steps_mbps` for `step_ms`, then SPEEDTEST_END with the per-step counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedTest {
    pub session_id: u32,
    pub key_b64: String,
    pub media_port: u16,
    pub steps_mbps: Vec<u32>,
    pub step_ms: u32,
    /// Host send pacing for streams (Mbit/s); a stream cannot use more than this.
    pub pace_mbps: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ping {
    pub t: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    pub t: u64,
    pub host_t: u64,
}

/// `ERROR {code, message}`. Codes used by this crate: `unknown_type`,
/// `unexpected_type`, `bad_request`, `unauthorized`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReply {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    pub name: String,
}

/// Host's acknowledgement of `PAIR_REQUEST` (sent as `PAIR_REQUEST`, like
/// `LIBRARY`/`ARTWORK` replies): the PIN is now shown on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairAccepted {
    pub expires_in_s: u32,
    pub rounds: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairCommit {
    pub i: u8,
    #[serde(with = "b64_array")]
    pub c: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairReveal {
    pub i: u8,
    #[serde(with = "b64_array")]
    pub n: [u8; 16],
}

/// Client → host: "all 20 host commitments verified". Host → client:
/// "client stored as paired" (with `host_name`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairOk {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairFailed {
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Empty {}

// ---------------------------------------------------------------- message

/// One control message (without its `id`, see [`Envelope`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    /// client → host
    Hello(Hello),
    /// host → client
    HelloOk(HelloOk),
    /// client → host `LIBRARY`
    LibraryRequest,
    /// host → client `LIBRARY`
    Library(Library),
    /// client → host `ARTWORK`
    ArtworkRequest(ArtworkRequest),
    /// host → client `ARTWORK`
    Artwork(Artwork),
    /// client → host
    Launch(Launch),
    /// host → client
    Session(Session),
    /// client → host
    Stop,
    /// client → host `ADJUST`
    Adjust(Adjust),
    /// client → host `POWER`
    Power(Power),
    /// client → host `CLIENT_STATS` (no reply)
    ClientStats(ClientStats),
    /// client → host
    Ping(Ping),
    /// host → client
    Pong(Pong),
    /// both directions
    Error(ErrorReply),
    /// client → host `PAIR_REQUEST`
    PairRequest(PairRequest),
    /// host → client `PAIR_REQUEST` (acknowledgement)
    PairAccepted(PairAccepted),
    /// both directions
    PairCommit(PairCommit),
    /// both directions
    PairReveal(PairReveal),
    /// both directions
    PairOk(PairOk),
    /// both directions
    PairFailed(PairFailed),
    /// client → host `SPEEDTEST` (no session may be running)
    SpeedTestRequest,
    /// host → client `SPEEDTEST`: one-off media key and the test plan
    SpeedTest(SpeedTest),
}

impl ControlMessage {
    /// The wire `"type"` value.
    pub fn type_name(&self) -> &'static str {
        use ControlMessage::*;
        match self {
            Hello(_) => "HELLO",
            HelloOk(_) => "HELLO_OK",
            LibraryRequest | Library(_) => "LIBRARY",
            ArtworkRequest(_) | Artwork(_) => "ARTWORK",
            Launch(_) => "LAUNCH",
            Session(_) => "SESSION",
            Stop => "STOP",
            Adjust(_) => "ADJUST",
            Power(_) => "POWER",
            ClientStats(_) => "CLIENT_STATS",
            Ping(_) => "PING",
            Pong(_) => "PONG",
            Error(_) => "ERROR",
            PairRequest(_) | PairAccepted(_) => "PAIR_REQUEST",
            PairCommit(_) => "PAIR_COMMIT",
            PairReveal(_) => "PAIR_REVEAL",
            PairOk(_) => "PAIR_OK",
            PairFailed(_) => "PAIR_FAILED",
            SpeedTestRequest | SpeedTest(_) => "SPEEDTEST",
        }
    }

    /// Whether this message is one of the pairing messages, which the host
    /// accepts from unpaired clients.
    pub fn is_pairing(&self) -> bool {
        use ControlMessage::*;
        matches!(
            self,
            PairRequest(_) | PairAccepted(_) | PairCommit(_) | PairReveal(_) | PairOk(_) | PairFailed(_)
        )
    }

    fn body(&self) -> Result<Value, serde_json::Error> {
        use ControlMessage::*;
        match self {
            Hello(b) => serde_json::to_value(b),
            HelloOk(b) => serde_json::to_value(b),
            LibraryRequest | Stop | SpeedTestRequest => serde_json::to_value(Empty {}),
            Library(b) => serde_json::to_value(b),
            ArtworkRequest(b) => serde_json::to_value(b),
            Artwork(b) => serde_json::to_value(b),
            Launch(b) => serde_json::to_value(b),
            Adjust(b) => serde_json::to_value(b),
            Power(b) => serde_json::to_value(b),
            ClientStats(b) => serde_json::to_value(b),
            Session(b) => serde_json::to_value(b),
            Ping(b) => serde_json::to_value(b),
            Pong(b) => serde_json::to_value(b),
            Error(b) => serde_json::to_value(b),
            PairRequest(b) => serde_json::to_value(b),
            PairAccepted(b) => serde_json::to_value(b),
            PairCommit(b) => serde_json::to_value(b),
            PairReveal(b) => serde_json::to_value(b),
            PairOk(b) => serde_json::to_value(b),
            PairFailed(b) => serde_json::to_value(b),
            SpeedTest(b) => serde_json::to_value(b),
        }
    }
}

/// A message plus its request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub id: Option<u64>,
    pub message: ControlMessage,
}

impl Envelope {
    pub fn new(id: Option<u64>, message: ControlMessage) -> Self {
        Self { id, message }
    }

    /// Serialises to the JSON payload (without length prefix).
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        let mut obj = match self.message.body().map_err(EncodeError::Json)? {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        obj.insert("type".into(), Value::String(self.message.type_name().into()));
        if let Some(id) = self.id {
            obj.insert("id".into(), Value::from(id));
        }
        let bytes = serde_json::to_vec(&Value::Object(obj)).map_err(EncodeError::Json)?;
        if bytes.len() > MAX_FRAME_LEN {
            return Err(EncodeError::TooLarge(bytes.len()));
        }
        Ok(bytes)
    }

    /// Parses a JSON payload sent by `from`.
    pub fn decode(payload: &[u8], from: Sender) -> Result<Self, DecodeError> {
        if payload.len() > MAX_FRAME_LEN {
            return Err(DecodeError::TooLarge(payload.len()));
        }
        let value: Value =
            serde_json::from_slice(payload).map_err(|e| DecodeError::Json(e.to_string()))?;
        let Value::Object(mut obj) = value else {
            return Err(DecodeError::NotAnObject);
        };
        let id = match obj.remove("id") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or(DecodeError::InvalidId)?),
        };
        let ty = match obj.remove("type") {
            Some(Value::String(s)) => s,
            _ => return Err(DecodeError::MissingType { id }),
        };
        let body = Value::Object(obj);
        let message = parse_body(&ty, from, body, id)?;
        if from == Sender::Client && requires_id(&message) && id.is_none() {
            return Err(DecodeError::MissingId {
                ty: message.type_name(),
            });
        }
        Ok(Self { id, message })
    }
}

/// Client requests that expect a reply must carry an id.
fn requires_id(m: &ControlMessage) -> bool {
    use ControlMessage::*;
    matches!(
        m,
        Hello(_) | LibraryRequest | ArtworkRequest(_) | Launch(_) | Stop | Adjust(_) | Power(_) | Ping(_) | PairRequest(_) | SpeedTestRequest
    )
}

fn parse_body(
    ty: &str,
    from: Sender,
    body: Value,
    id: Option<u64>,
) -> Result<ControlMessage, DecodeError> {
    use ControlMessage as M;
    use Sender::*;
    fn p<T: serde::de::DeserializeOwned>(
        ty: &'static str,
        id: Option<u64>,
        body: Value,
    ) -> Result<T, DecodeError> {
        serde_json::from_value(body).map_err(|e| DecodeError::InvalidFields {
            ty,
            id,
            msg: e.to_string(),
        })
    }
    let unexpected = |ty: &'static str| DecodeError::UnexpectedType { ty, id, from };
    Ok(match (ty, from) {
        ("HELLO", Client) => M::Hello(p("HELLO", id, body)?),
        ("HELLO", Host) => return Err(unexpected("HELLO")),
        ("HELLO_OK", Host) => M::HelloOk(p("HELLO_OK", id, body)?),
        ("HELLO_OK", Client) => return Err(unexpected("HELLO_OK")),
        ("LIBRARY", Client) => {
            p::<Empty>("LIBRARY", id, body)?;
            M::LibraryRequest
        }
        ("LIBRARY", Host) => M::Library(p("LIBRARY", id, body)?),
        ("ARTWORK", Client) => M::ArtworkRequest(p("ARTWORK", id, body)?),
        ("ARTWORK", Host) => M::Artwork(p("ARTWORK", id, body)?),
        ("LAUNCH", Client) => M::Launch(p("LAUNCH", id, body)?),
        ("LAUNCH", Host) => return Err(unexpected("LAUNCH")),
        ("SESSION", Host) => M::Session(p("SESSION", id, body)?),
        ("SESSION", Client) => return Err(unexpected("SESSION")),
        ("STOP", Client) => {
            p::<Empty>("STOP", id, body)?;
            M::Stop
        }
        ("STOP", Host) => return Err(unexpected("STOP")),
        ("ADJUST", Client) => M::Adjust(p("ADJUST", id, body)?),
        ("ADJUST", Host) => return Err(unexpected("ADJUST")),
        ("POWER", Client) => M::Power(p("POWER", id, body)?),
        ("POWER", Host) => return Err(unexpected("POWER")),
        ("CLIENT_STATS", Client) => M::ClientStats(p("CLIENT_STATS", id, body)?),
        ("CLIENT_STATS", Host) => return Err(unexpected("CLIENT_STATS")),
        ("PING", Client) => M::Ping(p("PING", id, body)?),
        ("PING", Host) => return Err(unexpected("PING")),
        ("PONG", Host) => M::Pong(p("PONG", id, body)?),
        ("PONG", Client) => return Err(unexpected("PONG")),
        ("ERROR", _) => M::Error(p("ERROR", id, body)?),
        ("PAIR_REQUEST", Client) => M::PairRequest(p("PAIR_REQUEST", id, body)?),
        ("PAIR_REQUEST", Host) => M::PairAccepted(p("PAIR_REQUEST", id, body)?),
        ("PAIR_COMMIT", _) => M::PairCommit(p("PAIR_COMMIT", id, body)?),
        ("PAIR_REVEAL", _) => M::PairReveal(p("PAIR_REVEAL", id, body)?),
        ("PAIR_OK", _) => M::PairOk(p("PAIR_OK", id, body)?),
        ("PAIR_FAILED", _) => M::PairFailed(p("PAIR_FAILED", id, body)?),
        ("SPEEDTEST", Client) => {
            p::<Empty>("SPEEDTEST", id, body)?;
            M::SpeedTestRequest
        }
        ("SPEEDTEST", Host) => M::SpeedTest(p("SPEEDTEST", id, body)?),
        (other, _) => {
            return Err(DecodeError::UnknownType {
                ty: truncate(other, 64),
                id,
            });
        }
    })
}

fn truncate(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("JSON encoding failed: {0}")]
    Json(serde_json::Error),
    #[error("message is {0} bytes, limit is {MAX_FRAME_LEN}")]
    TooLarge(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("frame of {0} bytes exceeds limit {MAX_FRAME_LEN}")]
    TooLarge(usize),
    #[error("invalid JSON: {0}")]
    Json(String),
    #[error("frame is not a JSON object")]
    NotAnObject,
    #[error("\"id\" is not an unsigned integer")]
    InvalidId,
    #[error("missing or non-string \"type\"")]
    MissingType { id: Option<u64> },
    #[error("unknown message type {ty:?}")]
    UnknownType { ty: String, id: Option<u64> },
    #[error("{ty} may not be sent by the {from:?}")]
    UnexpectedType {
        ty: &'static str,
        id: Option<u64>,
        from: Sender,
    },
    #[error("invalid {ty} fields: {msg}")]
    InvalidFields {
        ty: &'static str,
        id: Option<u64>,
        msg: String,
    },
    #[error("{ty} request without \"id\"")]
    MissingId { ty: &'static str },
}

impl DecodeError {
    /// The request id, if it could be read, to echo in the `ERROR` reply.
    pub fn id(&self) -> Option<u64> {
        match self {
            Self::MissingType { id }
            | Self::UnknownType { id, .. }
            | Self::UnexpectedType { id, .. }
            | Self::InvalidFields { id, .. } => *id,
            _ => None,
        }
    }

    /// `ERROR` reply for this failure.
    pub fn to_error_reply(&self) -> Envelope {
        let code = match self {
            Self::UnknownType { .. } => "unknown_type",
            Self::UnexpectedType { .. } => "unexpected_type",
            _ => "bad_request",
        };
        Envelope::new(
            self.id(),
            ControlMessage::Error(ErrorReply {
                code: code.into(),
                message: self.to_string(),
            }),
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("frame length {0} exceeds limit {MAX_FRAME_LEN}")]
    TooLarge(usize),
    #[error(transparent)]
    Encode(#[from] EncodeError),
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

/// Reads one length-prefixed frame payload. Oversize lengths are rejected
/// before allocating.
pub fn read_frame(r: &mut impl Read) -> Result<Vec<u8>, FrameError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(len));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Writes one frame (length prefix + payload) and flushes.
pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> Result<(), FrameError> {
    if payload.len() > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(payload.len()));
    }
    let mut buf = Vec::with_capacity(4 + payload.len());
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend_from_slice(payload);
    w.write_all(&buf)?;
    w.flush()?;
    Ok(())
}

/// Reads and decodes one message sent by `from`.
///
/// A `FrameError::Decode` leaves the stream in sync (the whole frame was
/// consumed), so the caller may answer with [`DecodeError::to_error_reply`]
/// and continue; `Io`/`TooLarge` mean the connection must be closed.
pub fn read_message(r: &mut impl Read, from: Sender) -> Result<Envelope, FrameError> {
    let payload = read_frame(r)?;
    Ok(Envelope::decode(&payload, from)?)
}

pub fn write_message(w: &mut impl Write, env: &Envelope) -> Result<(), FrameError> {
    let payload = env.encode()?;
    write_frame(w, &payload)
}

/// Serde helper: fixed-size byte arrays as standard base64 strings.
mod b64_array {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer, const N: usize>(v: &[u8; N], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>, const N: usize>(d: D) -> Result<[u8; N], D::Error> {
        let s = String::deserialize(d)?;
        if s.len() > 4 * N.div_ceil(3) {
            return Err(serde::de::Error::custom("base64 field too long"));
        }
        let v = STANDARD.decode(s.as_bytes()).map_err(serde::de::Error::custom)?;
        v.try_into()
            .map_err(|v: Vec<u8>| serde::de::Error::custom(format!("expected {N} bytes, got {}", v.len())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(env: Envelope, from: Sender) {
        let bytes = env.encode().unwrap();
        let back = Envelope::decode(&bytes, from).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn all_messages_roundtrip() {
        use ControlMessage as M;
        let c = Sender::Client;
        let h = Sender::Host;
        roundtrip(
            Envelope::new(
                Some(1),
                M::Hello(Hello {
                    client_name: "TV".into(),
                    codecs: vec!["h264".into(), "hevc".into()],
                    max_width: 3840,
                    max_height: 2160,
                    max_fps: 60,
                    audio: vec!["pcm".into()],
        features: vec![],
                }),
            ),
            c,
        );
        roundtrip(
            Envelope::new(Some(1), M::HelloOk(HelloOk { host_name: "pc".into(), protocol: 1, mac: Some("0a:1b:2c:3d:4e:5f".into()), tailscale: Some("100.101.102.103".into()), features: vec!["client_stats".into()] })),
            h,
        );
        roundtrip(
            Envelope::new(
                None,
                M::ClientStats(ClientStats {
                    received_fps_x10: 600,
                    shown_fps_x10: 598,
                    received_kbps: 30_000,
                    lost_frames: 1,
                    idr_requests: 2,
                    decode_avg_us: Some(5_500),
                    decode_max_us: Some(9_000),
                    rtt_us: Some(3_200),
                    output: Some("yuv".into()),
                    ..Default::default()
                }),
            ),
            c,
        );
        roundtrip(Envelope::new(Some(2), M::LibraryRequest), c);
        roundtrip(
            Envelope::new(
                Some(2),
                M::Library(Library {
                    games: vec![GameInfo {
                        id: "steam:1".into(),
                        title: "T".into(),
                        source: "steam".into(),
                        last_played: Some(5),
                        has_cover: true,
                        has_hero: false,
                        has_logo: true,
                        art_rev: "0a1b2c3d".into(),
                    }],
                }),
            ),
            h,
        );
        roundtrip(
            Envelope::new(
                Some(3),
                M::ArtworkRequest(ArtworkRequest { game_id: "g".into(), kind: ArtworkKind::Hero }),
            ),
            c,
        );
        roundtrip(
            Envelope::new(
                Some(3),
                M::Artwork(Artwork {
                    game_id: "g".into(),
                    kind: ArtworkKind::Cover,
                    mime: "image/png".into(),
                    data_b64: "AAAA".into(),
                }),
            ),
            h,
        );
        roundtrip(
            Envelope::new(
                Some(4),
                M::Launch(Launch {
                    game_id: "g".into(),
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    bitrate_kbps: 20000,
                    audio: "tv".into(),
                    adaptive_bitrate: true,
                }),
            ),
            c,
        );
        let mut s = Session::state(SessionState::Streaming);
        s.session_id = Some(7);
        s.media_port = Some(48100);
        s.key_b64 = Some("AAAAAAAAAAAAAAAAAAAAAA==".into());
        roundtrip(Envelope::new(Some(4), M::Session(s)), h);
        roundtrip(Envelope::new(None, M::Session(Session::state(SessionState::Idle))), h);
        roundtrip(Envelope::new(Some(5), M::Stop), c);
        roundtrip(Envelope::new(Some(6), M::Ping(Ping { t: 9 })), c);
        roundtrip(Envelope::new(Some(6), M::Pong(Pong { t: 9, host_t: 10 })), h);
        for from in [c, h] {
            roundtrip(
                Envelope::new(
                    Some(7),
                    M::Error(ErrorReply { code: "x".into(), message: "y".into() }),
                ),
                from,
            );
            roundtrip(Envelope::new(None, M::PairCommit(PairCommit { i: 3, c: [7; 32] })), from);
            roundtrip(Envelope::new(None, M::PairReveal(PairReveal { i: 3, n: [9; 16] })), from);
            roundtrip(Envelope::new(None, M::PairOk(PairOk::default())), from);
            roundtrip(Envelope::new(None, M::PairFailed(PairFailed { reason: "r".into() })), from);
        }
        roundtrip(Envelope::new(Some(8), M::PairRequest(PairRequest { name: "TV".into() })), c);
        roundtrip(
            Envelope::new(
                Some(8),
                M::PairAccepted(PairAccepted { expires_in_s: 120, rounds: 20 }),
            ),
            h,
        );
    }

    #[test]
    fn wire_shape_is_flat_with_type_and_id() {
        let env = Envelope::new(Some(42), ControlMessage::Ping(Ping { t: 1 }));
        let v: Value = serde_json::from_slice(&env.encode().unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"type": "PING", "id": 42, "t": 1}));
        let env = Envelope::new(None, ControlMessage::PairReveal(PairReveal { i: 1, n: [0; 16] }));
        let v: Value = serde_json::from_slice(&env.encode().unwrap()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"type": "PAIR_REVEAL", "i": 1, "n": "AAAAAAAAAAAAAAAAAAAAAA=="})
        );
    }

    #[test]
    fn power_is_a_client_request() {
        let env = Envelope::decode(br#"{"type":"POWER","id":5,"action":"sleep"}"#, Sender::Client).unwrap();
        assert_eq!(env.message, ControlMessage::Power(Power { action: "sleep".into() }));
        assert!(Envelope::decode(br#"{"type":"POWER","action":"sleep"}"#, Sender::Client).is_err(), "needs an id");
        assert!(Envelope::decode(br#"{"type":"POWER","id":5,"action":"sleep"}"#, Sender::Host).is_err());
    }

    #[test]
    fn adjust_partial_fields() {
        let env = Envelope::decode(br#"{"type":"ADJUST","id":3,"audio":"pc"}"#, Sender::Client).unwrap();
        assert_eq!(env.message, ControlMessage::Adjust(Adjust { bitrate_kbps: None, audio: Some("pc".into()), monitor: None }));
        let env = Envelope::new(Some(4), ControlMessage::Adjust(Adjust { bitrate_kbps: Some(20_000), audio: None, monitor: None }));
        let v: Value = serde_json::from_slice(&env.encode().unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"type": "ADJUST", "id": 4, "bitrate_kbps": 20000}));
        assert!(Envelope::decode(br#"{"type":"ADJUST"}"#, Sender::Client).is_err(), "needs an id");
        assert!(Envelope::decode(br#"{"type":"ADJUST","id":1}"#, Sender::Host).is_err());
    }

    #[test]
    fn unknown_type_is_error_with_id() {
        let e = Envelope::decode(br#"{"type":"FORMAT_C","id":9}"#, Sender::Client).unwrap_err();
        assert!(matches!(e, DecodeError::UnknownType { .. }));
        assert_eq!(e.id(), Some(9));
        let reply = e.to_error_reply();
        assert_eq!(reply.id, Some(9));
        match reply.message {
            ControlMessage::Error(er) => assert_eq!(er.code, "unknown_type"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn direction_is_enforced() {
        let e = Envelope::decode(br#"{"type":"SESSION","id":1,"state":"Idle"}"#, Sender::Client)
            .unwrap_err();
        assert!(matches!(e, DecodeError::UnexpectedType { .. }));
        let e = Envelope::decode(br#"{"type":"LAUNCH","id":1}"#, Sender::Host).unwrap_err();
        assert!(matches!(e, DecodeError::UnexpectedType { .. }));
    }

    #[test]
    fn malformed_inputs_never_panic() {
        let cases: &[&[u8]] = &[
            b"",
            b"null",
            b"[]",
            b"\"PING\"",
            b"{}",
            br#"{"type":5}"#,
            br#"{"type":"PING"}"#,              // missing id
            br#"{"type":"PING","id":-1,"t":1}"#, // bad id
            br#"{"type":"PING","id":1}"#,        // missing t
            br#"{"type":"PING","id":1,"t":"x"}"#,
            br#"{"type":"PAIR_COMMIT","i":1,"c":"AAAA"}"#, // wrong length
            br#"{"type":"PAIR_COMMIT","i":1,"c":"!!!!"}"#, // not base64
            br#"{"type":"PAIR_COMMIT","i":300,"c":"AAAA"}"#,
            br#"{"type":"ARTWORK","id":1,"game_id":"g","kind":"wallpaper"}"#,
            b"\xff\xfe",
            br#"{"type":"HELLO","id":1,"#,
        ];
        for c in cases {
            assert!(Envelope::decode(c, Sender::Client).is_err(), "{:?}", String::from_utf8_lossy(c));
        }
        // Long commitment strings are refused before decoding.
        let long = format!(r#"{{"type":"PAIR_COMMIT","i":1,"c":"{}"}}"#, "A".repeat(10_000));
        assert!(Envelope::decode(long.as_bytes(), Sender::Client).is_err());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let env = Envelope::decode(br#"{"type":"PING","id":1,"t":2,"future":true}"#, Sender::Client)
            .unwrap();
        assert_eq!(env.message, ControlMessage::Ping(Ping { t: 2 }));
    }

    #[test]
    fn frame_roundtrip_and_limits() {
        let env = Envelope::new(Some(1), ControlMessage::Ping(Ping { t: 3 }));
        let mut buf = Vec::new();
        write_message(&mut buf, &env).unwrap();
        write_message(&mut buf, &env).unwrap();
        let mut r = &buf[..];
        assert_eq!(read_message(&mut r, Sender::Client).unwrap(), env);
        assert_eq!(read_message(&mut r, Sender::Client).unwrap(), env);
        assert!(matches!(read_message(&mut r, Sender::Client), Err(FrameError::Io(_))));

        // Oversize length prefix: rejected without reading/allocating.
        let mut big = ((MAX_FRAME_LEN + 1) as u32).to_be_bytes().to_vec();
        big.extend_from_slice(b"{}");
        assert!(matches!(read_frame(&mut &big[..]), Err(FrameError::TooLarge(_))));
        let mut huge = u32::MAX.to_be_bytes().to_vec();
        huge.push(0);
        assert!(matches!(read_frame(&mut &huge[..]), Err(FrameError::TooLarge(_))));

        // Exactly the limit is allowed.
        let payload = vec![b' '; MAX_FRAME_LEN];
        let mut buf = Vec::new();
        write_frame(&mut buf, &payload).unwrap();
        assert_eq!(read_frame(&mut &buf[..]).unwrap().len(), MAX_FRAME_LEN);
        assert!(matches!(
            write_frame(&mut Vec::new(), &vec![0u8; MAX_FRAME_LEN + 1]),
            Err(FrameError::TooLarge(_))
        ));

        // Truncated frame.
        let mut t = 10u32.to_be_bytes().to_vec();
        t.extend_from_slice(b"{}");
        assert!(matches!(read_frame(&mut &t[..]), Err(FrameError::Io(_))));
    }

    #[test]
    fn oversize_message_is_not_encoded() {
        let env = Envelope::new(
            Some(1),
            ControlMessage::Artwork(Artwork {
                game_id: "g".into(),
                kind: ArtworkKind::Cover,
                mime: "image/png".into(),
                data_b64: "A".repeat(MAX_FRAME_LEN),
            }),
        );
        assert!(matches!(env.encode(), Err(EncodeError::TooLarge(_))));
    }

    #[test]
    fn decode_error_keeps_stream_in_sync() {
        let mut buf = Vec::new();
        write_frame(&mut buf, br#"{"type":"NOPE","id":1}"#).unwrap();
        write_message(&mut buf, &Envelope::new(Some(2), ControlMessage::Stop)).unwrap();
        let mut r = &buf[..];
        assert!(matches!(read_message(&mut r, Sender::Client), Err(FrameError::Decode(_))));
        assert_eq!(read_message(&mut r, Sender::Client).unwrap().id, Some(2));
    }
}
