//! Minimal H.264 / HEVC Annex-B inspection used for verification and fallbacks.
//!
//! NAL header layouts: H.264 `nal_unit_type` is the low 5 bits of the first
//! byte (ITU-T H.264 §7.3.1); HEVC `nal_unit_type` is bits 1..6 of the first
//! byte of a 2-byte header (ITU-T H.265 §7.3.1.2, Table 7-1).

use crate::Codec;

/// Iterates NAL unit payloads (without start codes).
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|&n| n - 3).unwrap_or(data.len());
        // A 4-byte start code leaves a trailing zero on the previous NAL.
        while end > s && data[end - 1] == 0 && k + 1 < starts.len() {
            end -= 1;
        }
        out.push(&data[s..end]);
    }
    out.into_iter()
}

/// H.264 nal_unit_type of a NAL payload.
pub fn h264_nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| b & 0x1f)
}

pub fn contains_idr(data: &[u8]) -> bool {
    nal_units(data).any(|n| h264_nal_type(n) == Some(5))
}

pub fn contains_sps_pps(data: &[u8]) -> bool {
    let types: Vec<u8> = nal_units(data).filter_map(h264_nal_type).collect();
    types.contains(&7) && types.contains(&8)
}

// HEVC nal_unit_type values (H.265 Table 7-1).
pub const HEVC_NAL_IDR_W_RADL: u8 = 19;
pub const HEVC_NAL_IDR_N_LP: u8 = 20;
pub const HEVC_NAL_CRA: u8 = 21;
pub const HEVC_NAL_VPS: u8 = 32;
pub const HEVC_NAL_SPS: u8 = 33;
pub const HEVC_NAL_PPS: u8 = 34;

/// HEVC nal_unit_type of a NAL payload (needs the 2-byte header).
pub fn hevc_nal_type(nal: &[u8]) -> Option<u8> {
    (nal.len() >= 2).then(|| (nal[0] >> 1) & 0x3f)
}

/// True if the access unit contains an HEVC IDR picture (types 19/20).
pub fn hevc_contains_idr(data: &[u8]) -> bool {
    nal_units(data).any(|n| matches!(hevc_nal_type(n), Some(HEVC_NAL_IDR_W_RADL | HEVC_NAL_IDR_N_LP)))
}

/// True if the access unit contains an HEVC random-access point a decoder
/// can start from (IDR or CRA; BLA is never produced by our encoder).
pub fn hevc_contains_irap(data: &[u8]) -> bool {
    nal_units(data).any(|n| matches!(hevc_nal_type(n), Some(HEVC_NAL_IDR_W_RADL..=HEVC_NAL_CRA)))
}

/// True if VPS, SPS and PPS are all present.
pub fn hevc_contains_parameter_sets(data: &[u8]) -> bool {
    let types: Vec<u8> = nal_units(data).filter_map(hevc_nal_type).collect();
    [HEVC_NAL_VPS, HEVC_NAL_SPS, HEVC_NAL_PPS].iter().all(|t| types.contains(t))
}

/// Codec-dispatching keyframe test (H.264 IDR; HEVC IDR or CRA).
pub fn contains_keyframe(codec: Codec, data: &[u8]) -> bool {
    match codec {
        Codec::H264 => contains_idr(data),
        Codec::Hevc => hevc_contains_irap(data),
    }
}

/// Codec-dispatching test for in-band parameter sets (H.264 SPS+PPS; HEVC
/// VPS+SPS+PPS), i.e. whether a decoder can be configured from this AU.
pub fn contains_parameter_sets(codec: Codec, data: &[u8]) -> bool {
    match codec {
        Codec::H264 => contains_sps_pps(data),
        Codec::Hevc => hevc_contains_parameter_sets(data),
    }
}

/// Filler data NAL type: H.264 12 (§7.3.2.7, Table 7-1), HEVC FD_NUT 38 (Table 7-1).
fn is_filler(codec: Codec, nal: &[u8]) -> bool {
    match codec {
        Codec::H264 => h264_nal_type(nal) == Some(12),
        Codec::Hevc => hevc_nal_type(nal) == Some(38),
    }
}

/// Removes filler data NAL units (CBR padding: decoders discard them, so they only cost bandwidth).
/// Returns `None` when there are none (the access unit is left untouched); otherwise the remaining
/// NAL units, each with a 4-byte start code.
pub fn strip_filler(codec: Codec, data: &[u8]) -> Option<Vec<u8>> {
    if !nal_units(data).any(|n| is_filler(codec, n)) {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    for nal in nal_units(data).filter(|n| !is_filler(codec, n)) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9];
        let n: Vec<&[u8]> = nal_units(&d).collect();
        assert_eq!(n, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 9, 9][..]]);
        assert!(contains_idr(&d));
        assert!(contains_sps_pps(&d));
    }

    #[test]
    fn hevc_nal_types() {
        // VPS 0x40 01, SPS 0x42 01, PPS 0x44 01, IDR_W_RADL 0x26 01, TRAIL_R 0x02 01.
        let idr = [0, 0, 0, 1, 0x40, 1, 9, 0, 0, 1, 0x42, 1, 9, 0, 0, 1, 0x44, 1, 9, 0, 0, 1, 0x26, 1, 9];
        assert!(hevc_contains_parameter_sets(&idr));
        assert!(hevc_contains_idr(&idr));
        assert!(contains_keyframe(Codec::Hevc, &idr));
        assert!(contains_parameter_sets(Codec::Hevc, &idr));
        let types: Vec<u8> = nal_units(&idr).filter_map(hevc_nal_type).collect();
        assert_eq!(types, vec![32, 33, 34, 19]);
        let p = [0, 0, 1, 0x02, 1, 7];
        assert!(!hevc_contains_irap(&p));
        assert!(!contains_parameter_sets(Codec::Hevc, &p));
        let cra = [0, 0, 1, 0x2a, 1, 7]; // type 21
        assert!(hevc_contains_irap(&cra) && !hevc_contains_idr(&cra));
    }

    #[test]
    fn strips_filler_only() {
        let h264 = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x41, 7, 7, 0, 0, 1, 0x0c, 0xff, 0xff, 0x80];
        assert_eq!(strip_filler(Codec::H264, &h264).unwrap(), vec![0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 7, 7]);
        assert_eq!(strip_filler(Codec::H264, &h264[..12]), None);
        // HEVC FD_NUT: first header byte 38 << 1 = 0x4c.
        let hevc = [0, 0, 1, 0x02, 1, 7, 0, 0, 1, 0x4c, 1, 0xff, 0x80];
        assert_eq!(strip_filler(Codec::Hevc, &hevc).unwrap(), vec![0, 0, 0, 1, 0x02, 1, 7]);
    }

    #[test]
    fn p_frame_is_not_idr() {
        let d = [0, 0, 1, 0x41, 7, 7];
        assert!(!contains_idr(&d));
        assert!(!contains_sps_pps(&d));
    }
}
