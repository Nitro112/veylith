//! Game audio for the streaming host: WASAPI **process loopback** capture of
//! the game's process tree, and re-chunking into 5 ms PCM packets
//! (PROTOCOL.md "AUDIO (type 0x13)").
//!
//! # What process loopback does
//! Windows 10 2004 (build 19041)+ can capture the audio *rendered by one
//! process and its child processes* instead of a whole endpoint:
//! `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, …)`
//! with `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK` and
//! `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`. Sources:
//! * Microsoft Learn, `AUDIOCLIENT_ACTIVATION_PARAMS`,
//!   `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`, `ActivateAudioInterfaceAsync`.
//! * Microsoft's "ApplicationLoopback" sample
//!   (Windows-classic-samples/Samples/ApplicationLoopback): PROPVARIANT of
//!   type `VT_BLOB` pointing at the params, a completion handler that is an
//!   agile object, explicit capture format (GetMixFormat is not implemented
//!   for the process-loopback client), `AUDCLNT_STREAMFLAGS_LOOPBACK |
//!   AUDCLNT_STREAMFLAGS_EVENTCALLBACK` in shared mode.
//!
//! Consequences that matter for the console:
//! * Only the game's (tree's) audio is captured — not system sounds, other
//!   apps, or the host's own notification sounds.
//! * It is endpoint-independent: it captures what the process renders to
//!   whichever endpoint it uses, and works with any default output device.
//! * It does **not** mute the game on the PC's own speakers: the game still
//!   plays locally. Muting locally (e.g. per-session `ISimpleAudioVolume`
//!   would also mute the loopback stream; a dedicated/virtual default
//!   endpoint for the game is the likely fix) is an **open issue**.
//! * Observed on this host (Windows 11 build 26300, `veylith-host audio-test`):
//!   the stream delivers a 480-frame (10 ms) buffer every 10 ms even while
//!   the target renders nothing (and for PID 4, which plays nothing):
//!   ±1 LSB dither from the s16 conversion, `AUDCLNT_BUFFERFLAGS_SILENT`
//!   never set. Activation does not validate the PID. Silent-flag buffers
//!   are still honoured (zeros), and [`Packetizer`] synthesises silence if
//!   delivery ever stops, so the client clock keeps running.
//! * `GetMixFormat` returns E_NOTIMPL (0x80004001) on this client (observed).
//! * Captured level of a test tone was 13.1 dB below the source file (peak
//!   -59.2 vs -46.1 dBFS) with the endpoint master volume at -9.27 dB; which
//!   volume stages apply before the loopback tap is not yet established
//!   (open issue).
//! * A launcher that starts the real game outside its own process tree (e.g.
//!   via a broker service) is not captured; pass the game's PID instead.
//!
//! Output format is fixed: 48 kHz, 2 channels, s16 interleaved
//! (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | SRC_DEFAULT_QUALITY` let the audio
//! engine convert from the game's mix format).

pub mod opus;
mod packetizer;
pub mod session_mute;
mod wasapi;

pub use packetizer::{
    CHANNELS, DEFAULT_LATENCY_ALLOWANCE_US, PACKET_FRAMES, PACKET_SAMPLES, PACKET_US, Packet, Packetizer,
    PacketizerStats, SAMPLE_RATE,
};
pub use wasapi::{AudioCapture, AudioSink, CaptureStats, LoopbackTarget, host_time_us, start_packetized, start_packetized_target};

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    /// Stored as code + message, not as `windows::core::Error`, so no COM
    /// error object outlives the capture thread's COM apartment.
    #[error("Windows API error {hr:?}: {message}")]
    Windows { hr: windows::core::HRESULT, message: String },
    #[error("audio interface activation did not complete within {0} ms")]
    ActivationTimeout(u32),
    #[error("audio capture thread panicked")]
    ThreadPanicked,
}

impl From<windows::core::Error> for AudioError {
    fn from(e: windows::core::Error) -> Self {
        Self::Windows { hr: e.code(), message: e.message() }
    }
}

pub type Result<T> = std::result::Result<T, AudioError>;
