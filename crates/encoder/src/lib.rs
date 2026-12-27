//! Hardware video encoding of D3D11 textures.
//!
//! [`VideoEncoder`] is the vendor-neutral interface. Backends: [`amf::AmfEncoder`] (AMD, tuned) and
//! [`mf::MfEncoder`] (Media Foundation hardware encoder: NVIDIA, Intel, and AMD for testing).
//! [`open`] picks one. A native NVENC backend can plug in behind the same trait.

pub mod amf;
pub mod annexb;
pub mod mf;
pub mod sps;

use std::time::Duration;

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u64,
    /// Periodic IDR safety net; loss recovery uses on-demand IDRs.
    pub idr_interval_frames: u32,
}

/// One encoded access unit (Annex-B; parameter sets — SPS/PPS, plus VPS for
/// HEVC — in-band on IDR frames).
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub pts_100ns: i64,
    /// Time from `encode` call to colour-converted surface.
    pub convert_time: Duration,
    /// Time from `encode` call to bitstream available (includes conversion).
    pub encode_time: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum EncoderError {
    #[error("encoder not available: {0}")]
    Unavailable(String),
    #[error("unsupported configuration: {0}")]
    Unsupported(String),
    #[error("encoder backend error: {0}")]
    Backend(String),
    #[error("Windows API error: {0}")]
    Windows(#[from] windows::core::Error),
}

pub type Result<T> = std::result::Result<T, EncoderError>;

pub trait VideoEncoder: Send {
    fn name(&self) -> &str;
    fn config(&self) -> &EncoderConfig;
    /// Encodes one BGRA texture owned by the encoder's D3D11 device. Returns
    /// when the bitstream is ready; the texture may be reused afterwards.
    fn encode(&mut self, texture: &ID3D11Texture2D, pts_100ns: i64, force_idr: bool) -> Result<EncodedFrame>;
    /// Changes the bitrate of the running encoder (applies to the next frame). Backends that cannot
    /// return an error; the caller then rebuilds the encoder.
    fn set_bitrate(&mut self, _bitrate_bps: u64) -> Result<()> {
        Err(EncoderError::Backend("bitrate cannot change while encoding".into()))
    }
}

/// Which backend [`open`] uses: `Auto` tries AMF, then Media Foundation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    #[default]
    Auto,
    Amf,
    MediaFoundation,
}

impl Backend {
    /// `VEYLITH_ENCODER=amf|mf|auto` (unset or unknown = auto).
    pub fn from_env() -> Self {
        match std::env::var("VEYLITH_ENCODER").ok().as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("amf") => Backend::Amf,
            Some("mf") | Some("mediafoundation") => Backend::MediaFoundation,
            _ => Backend::Auto,
        }
    }
}

/// Opens a hardware encoder on `device` (the device owning the textures passed to `encode`).
/// `Auto` uses AMF when its runtime is installed (AMD) and falls back to Media Foundation when it is
/// not, or when AMF fails to start.
pub fn open(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    config: EncoderConfig,
    backend: Backend,
) -> Result<Box<dyn VideoEncoder>> {
    match backend {
        Backend::Amf => Ok(Box::new(amf::AmfEncoder::new(device, config)?)),
        Backend::MediaFoundation => Ok(Box::new(mf::MfEncoder::new(device, config)?)),
        Backend::Auto => match amf::AmfEncoder::new(device, config) {
            Ok(e) => Ok(Box::new(e)),
            Err(amf_err) => {
                tracing::info!("AMF unavailable ({amf_err}); trying the Media Foundation hardware encoder");
                mf::MfEncoder::new(device, config)
                    .map(|e| Box::new(e) as Box<dyn VideoEncoder>)
                    .map_err(|mf_err| EncoderError::Unavailable(format!("no hardware encoder: AMF: {amf_err}; Media Foundation: {mf_err}")))
            }
        },
    }
}
