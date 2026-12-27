//! Opus encode/decode for the AUDIO stream (PROTOCOL.md AUDIO codec 1).
//!
//! libopus (Xiph, BSD-3-Clause) built from source and linked statically through `opus-head-sys`
//! (vendored libopus, built with CMake at compile time; nothing extra ships with the apps). Calls used,
//! as documented in opus.h / opus_defines.h: `opus_encoder_create(48000, 2,
//! OPUS_APPLICATION_RESTRICTED_LOWDELAY)` (low-delay mode, no speech modes), `opus_encoder_ctl` with
//! OPUS_SET_BITRATE / OPUS_SET_COMPLEXITY, `opus_encode` on 5 ms frames (240 samples per channel, a
//! valid Opus frame size at 48 kHz), `opus_decoder_create` / `opus_decode` (NULL data = packet loss
//! concealment for one frame).

use opus_head_sys as ffi;
use std::os::raw::c_int;

/// Default stream bitrate (stereo game audio at 5 ms frames).
pub const DEFAULT_BITRATE: i32 = 128_000;
/// Largest Opus packet we send (well under one datagram).
pub const MAX_PACKET: usize = 1000;

#[derive(Debug, thiserror::Error)]
#[error("opus error {0}")]
pub struct OpusError(pub i32);

pub struct Encoder {
    st: *mut ffi::OpusEncoder,
    channels: usize,
}

// The state is only used from one thread at a time (moved into the capture callback).
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(sample_rate: u32, channels: usize, bitrate: i32) -> Result<Self, OpusError> {
        let mut err: c_int = 0;
        let st = unsafe {
            ffi::opus_encoder_create(sample_rate as i32, channels as c_int, ffi::OPUS_APPLICATION_RESTRICTED_LOWDELAY as c_int, &mut err)
        };
        if st.is_null() || err != ffi::OPUS_OK as c_int {
            return Err(OpusError(err));
        }
        unsafe {
            ffi::opus_encoder_ctl(st, ffi::OPUS_SET_BITRATE_REQUEST as c_int, bitrate as c_int);
            ffi::opus_encoder_ctl(st, ffi::OPUS_SET_COMPLEXITY_REQUEST as c_int, 8 as c_int);
        }
        Ok(Self { st, channels })
    }

    /// Encodes one frame of interleaved samples (a valid Opus frame size); appends the packet to `out`.
    pub fn encode(&mut self, pcm: &[i16], out: &mut Vec<u8>) -> Result<usize, OpusError> {
        let frames = pcm.len() / self.channels;
        out.clear();
        out.resize(MAX_PACKET, 0);
        let n = unsafe { ffi::opus_encode(self.st, pcm.as_ptr(), frames as c_int, out.as_mut_ptr(), MAX_PACKET as i32) };
        if n < 0 {
            out.clear();
            return Err(OpusError(n));
        }
        out.truncate(n as usize);
        Ok(n as usize)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_encoder_destroy(self.st) }
    }
}

pub struct Decoder {
    st: *mut ffi::OpusDecoder,
    channels: usize,
}

unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(sample_rate: u32, channels: usize) -> Result<Self, OpusError> {
        let mut err: c_int = 0;
        let st = unsafe { ffi::opus_decoder_create(sample_rate as i32, channels as c_int, &mut err) };
        if st.is_null() || err != ffi::OPUS_OK as c_int {
            return Err(OpusError(err));
        }
        Ok(Self { st, channels })
    }

    /// Decodes one packet (or conceals a lost one with `None`, `frames` long) into interleaved samples.
    pub fn decode(&mut self, packet: Option<&[u8]>, frames: usize, out: &mut Vec<i16>) -> Result<usize, OpusError> {
        out.clear();
        out.resize(frames * self.channels, 0);
        let (ptr, len) = packet.map_or((std::ptr::null(), 0), |p| (p.as_ptr(), p.len() as i32));
        let n = unsafe { ffi::opus_decode(self.st, ptr, len, out.as_mut_ptr(), frames as c_int, 0) };
        if n < 0 {
            out.clear();
            return Err(OpusError(n));
        }
        out.truncate(n as usize * self.channels);
        Ok(n as usize)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_decoder_destroy(self.st) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_ms_stereo_roundtrip_keeps_a_tone() {
        let mut enc = Encoder::new(48_000, 2, DEFAULT_BITRATE).unwrap();
        let mut dec = Decoder::new(48_000, 2).unwrap();
        let (mut pkt, mut pcm, mut decoded) = (Vec::new(), Vec::new(), Vec::new());
        let mut total = 0usize;
        for f in 0..200 {
            let frame: Vec<i16> = (0..240)
                .flat_map(|i| {
                    let t = (f * 240 + i) as f64 / 48_000.0;
                    let v = ((t * 2.0 * std::f64::consts::PI * 1000.0).sin() * 8000.0) as i16;
                    [v, v]
                })
                .collect();
            let n = enc.encode(&frame, &mut pkt).unwrap();
            assert!(n > 0 && n < 300, "5 ms at 128 kbit/s is ~80 bytes, got {n}");
            total += n;
            dec.decode(Some(&pkt), 240, &mut pcm).unwrap();
            assert_eq!(pcm.len(), 480);
            decoded.extend_from_slice(&pcm);
        }
        // Average rate ≈ the target bitrate; the tone survives (RMS of the last half near 8000/√2).
        let kbps = total as f64 * 8.0 / 1.0 / 1000.0;
        assert!((80.0..200.0).contains(&kbps), "{kbps} kbit/s");
        let tail = &decoded[decoded.len() / 2..];
        let rms = (tail.iter().map(|&v| (v as f64).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
        assert!((4500.0..7000.0).contains(&rms), "rms {rms}");
        // Loss concealment produces a frame.
        assert_eq!(dec.decode(None, 240, &mut pcm).unwrap(), 240);
    }
}
