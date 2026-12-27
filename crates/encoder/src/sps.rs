//! H.264 SPS rewrite for low-latency decoding.
//!
//! Many hardware decoders (seen: MediaTek on a Philips TV, ~1.5 frames of
//! extra latency) hold decoded pictures for reordering unless the SPS VUI
//! carries `bitstream_restriction` with `max_num_reorder_frames = 0` and a
//! small `max_dec_frame_buffering`. AMF's ultra-low-latency H.264 output has
//! no B-frames but does not signal this. We rewrite the SPS (ITU-T H.264
//! §7.3.2.1.1 seq_parameter_set_data, Annex E.1.1 vui_parameters): every
//! field is copied bit-exactly up to `bitstream_restriction_flag`, then the
//! restriction is (re)written. Values follow common low-latency streaming
//! practice: motion vectors over pic boundaries allowed, max_bytes_per_pic_denom 2,
//! max_bits_per_mb_denom 1, log2 max MV length 16/16, reorder 0,
//! max_dec_frame_buffering = max_num_ref_frames (the spec's lower bound).

struct Reader<'a> {
    data: &'a [u8],
    pos: usize, // bit position
}

impl Reader<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let b = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(b as u32)
    }
    fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u32 << zeros) - 1 + self.bits(zeros)?)
    }
}

#[derive(Default)]
struct Writer {
    out: Vec<u8>,
    bitpos: u32,
}

impl Writer {
    fn bit(&mut self, b: u32) {
        if self.bitpos % 8 == 0 {
            self.out.push(0);
        }
        if b != 0 {
            *self.out.last_mut().unwrap() |= 1 << (7 - self.bitpos % 8);
        }
        self.bitpos += 1;
    }
    fn bits(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            self.bit((v >> i) & 1);
        }
    }
    fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        for _ in 0..len - 1 {
            self.bit(0);
        }
        for i in (0..len).rev() {
            self.bit(((x >> i) & 1) as u32);
        }
    }
    fn trailing(&mut self) {
        self.bit(1);
        while self.bitpos % 8 != 0 {
            self.bit(0);
        }
    }
}

/// Reads from `r` and writes the same syntax element to `w`.
struct Copy<'a, 'b> {
    r: Reader<'a>,
    w: &'b mut Writer,
}

impl Copy<'_, '_> {
    fn bits(&mut self, n: u32) -> Option<u32> {
        let v = self.r.bits(n)?;
        self.w.bits(n, v);
        Some(v)
    }
    fn flag(&mut self) -> Option<bool> {
        Some(self.bits(1)? == 1)
    }
    fn ue(&mut self) -> Option<u32> {
        let v = self.r.ue()?;
        self.w.ue(v);
        Some(v)
    }
    /// Signed exp-Golomb is copied via its ue code number.
    fn se(&mut self) -> Option<()> {
        self.ue().map(|_| ())
    }
    fn scaling_list(&mut self, size: usize) -> Option<()> {
        let (mut last, mut next) = (8i32, 8i32);
        for _ in 0..size {
            if next != 0 {
                let code = self.r.ue()?;
                self.w.ue(code);
                let delta = if code % 2 == 1 { code.div_ceil(2) as i32 } else { -((code / 2) as i32) };
                next = (last + delta + 256) % 256;
            }
            last = if next == 0 { last } else { next };
        }
        Some(())
    }
    fn hrd(&mut self) -> Option<()> {
        let cpb_cnt = self.ue()? + 1;
        self.bits(4)?; // bit_rate_scale
        self.bits(4)?; // cpb_size_scale
        for _ in 0..cpb_cnt {
            self.ue()?; // bit_rate_value_minus1
            self.ue()?; // cpb_size_value_minus1
            self.bits(1)?; // cbr_flag
        }
        self.bits(5)?; // initial_cpb_removal_delay_length_minus1
        self.bits(5)?; // cpb_removal_delay_length_minus1
        self.bits(5)?; // dpb_output_delay_length_minus1
        self.bits(5)?; // time_offset_length
        Some(())
    }
}

fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Rewrites one SPS NAL unit (with its 1-byte NAL header, without start
/// code). Returns None if the SPS cannot be parsed (caller keeps the original).
pub fn rewrite_sps_low_latency(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.first().map(|b| b & 0x1f) != Some(7) {
        return None;
    }
    let rbsp = unescape(&nal[1..]);
    let mut w = Writer::default();
    let mut c = Copy { r: Reader { data: &rbsp, pos: 0 }, w: &mut w };

    let profile_idc = c.bits(8)?;
    c.bits(8)?; // constraint flags + reserved
    c.bits(8)?; // level_idc
    c.ue()?; // seq_parameter_set_id
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma_format_idc = c.ue()?;
        if chroma_format_idc == 3 {
            c.bits(1)?;
        }
        c.ue()?; // bit_depth_luma_minus8
        c.ue()?; // bit_depth_chroma_minus8
        c.bits(1)?; // qpprime_y_zero_transform_bypass_flag
        if c.flag()? {
            let n = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..n {
                if c.flag()? {
                    c.scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    c.ue()?; // log2_max_frame_num_minus4
    match c.ue()? {
        0 => {
            c.ue()?;
        }
        1 => {
            c.bits(1)?;
            c.se()?;
            c.se()?;
            let n = c.ue()?;
            for _ in 0..n {
                c.se()?;
            }
        }
        _ => {}
    }
    let max_num_ref_frames = c.ue()?;
    c.bits(1)?; // gaps_in_frame_num_value_allowed_flag
    c.ue()?; // pic_width_in_mbs_minus1
    c.ue()?; // pic_height_in_map_units_minus1
    if !c.flag()? {
        c.bits(1)?; // mb_adaptive_frame_field_flag
    }
    c.bits(1)?; // direct_8x8_inference_flag
    if c.flag()? {
        for _ in 0..4 {
            c.ue()?; // frame_crop offsets
        }
    }

    // vui_parameters_present_flag
    let vui_present = c.r.bits(1)?;
    c.w.bit(1);
    if vui_present == 1 {
        if c.flag()? {
            // aspect_ratio_info_present
            if c.bits(8)? == 255 {
                c.bits(16)?;
                c.bits(16)?;
            }
        }
        if c.flag()? {
            c.bits(1)?; // overscan_appropriate_flag
        }
        if c.flag()? {
            // video_signal_type_present
            c.bits(3)?;
            c.bits(1)?;
            if c.flag()? {
                c.bits(24)?; // colour primaries, transfer, matrix
            }
        }
        if c.flag()? {
            c.ue()?;
            c.ue()?;
        }
        if c.flag()? {
            // timing_info_present
            c.bits(32)?;
            c.bits(32)?;
            c.bits(1)?;
        }
        let nal_hrd = c.flag()?;
        if nal_hrd {
            c.hrd()?;
        }
        let vcl_hrd = c.flag()?;
        if vcl_hrd {
            c.hrd()?;
        }
        if nal_hrd || vcl_hrd {
            c.bits(1)?; // low_delay_hrd_flag
        }
        c.bits(1)?; // pic_struct_present_flag
        // Existing bitstream_restriction (if any) is replaced; the rest of
        // the RBSP after it is only the trailing bits, so stop reading.
        c.r.bits(1)?;
    } else {
        // Minimal VUI: everything absent except bitstream_restriction.
        for _ in 0..5 {
            c.w.bit(0); // aspect, overscan, video_signal, chroma_loc, timing
        }
        c.w.bit(0); // nal_hrd
        c.w.bit(0); // vcl_hrd
        c.w.bit(0); // pic_struct_present
    }
    let w = c.w;
    w.bit(1); // bitstream_restriction_flag
    w.bit(1); // motion_vectors_over_pic_boundaries_flag
    w.ue(2); // max_bytes_per_pic_denom
    w.ue(1); // max_bits_per_mb_denom
    w.ue(16); // log2_max_mv_length_horizontal
    w.ue(16); // log2_max_mv_length_vertical
    w.ue(0); // max_num_reorder_frames
    w.ue(max_num_ref_frames.max(1)); // max_dec_frame_buffering
    w.trailing();

    let mut out = vec![nal[0]];
    out.extend(escape(&w.out));
    Some(out)
}

/// Rewrites every SPS in an Annex-B access unit. Returns None when the AU has
/// no SPS (nothing to do) or an SPS could not be parsed.
pub fn patch_access_unit(au: &[u8]) -> Option<Vec<u8>> {
    let nals: Vec<&[u8]> = crate::annexb::nal_units(au).collect();
    if !nals.iter().any(|n| crate::annexb::h264_nal_type(n) == Some(7)) {
        return None;
    }
    let mut out = Vec::with_capacity(au.len() + 16);
    for n in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        if crate::annexb::h264_nal_type(n) == Some(7) {
            out.extend(rewrite_sps_low_latency(n)?);
        } else {
            out.extend_from_slice(n);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb_roundtrip() {
        let mut w = Writer::default();
        for v in [0u32, 1, 2, 3, 7, 8, 255, 65535] {
            w.ue(v);
        }
        w.trailing();
        let mut r = Reader { data: &w.out, pos: 0 };
        for v in [0u32, 1, 2, 3, 7, 8, 255, 65535] {
            assert_eq!(r.ue(), Some(v));
        }
    }

    #[test]
    fn escape_roundtrip() {
        let raw = [0u8, 0, 1, 0, 0, 0, 0, 0, 3, 5, 0, 0];
        let e = escape(&raw);
        assert!(!e.windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2));
        assert_eq!(unescape(&e), raw);
    }

    #[test]
    fn baseline_sps_without_vui_gets_restriction() {
        // Build a minimal baseline SPS: profile 66, level 31, id 0,
        // log2_max_frame_num-4=0, poc type 2, 1 ref frame, 120x68 MBs (1920x1088),
        // frame_mbs_only=1, direct8x8=1, no cropping, no VUI.
        let mut w = Writer::default();
        w.bits(8, 66);
        w.bits(8, 0);
        w.bits(8, 31);
        w.ue(0);
        w.ue(0);
        w.ue(2);
        w.ue(1);
        w.bit(0);
        w.ue(119);
        w.ue(67);
        w.bit(1);
        w.bit(1);
        w.bit(0);
        w.bit(0); // vui absent
        w.trailing();
        let mut nal = vec![0x67];
        nal.extend(escape(&w.out));
        let out = rewrite_sps_low_latency(&nal).unwrap();
        // Re-parse: VUI flag now 1, and bitstream restriction present.
        let rbsp = unescape(&out[1..]);
        let mut r = Reader { data: &rbsp, pos: 0 };
        r.bits(24);
        for _ in 0..3 {
            r.ue(); // sps id, log2_max_frame_num, poc type
        }
        r.ue(); // max refs
        r.bits(1);
        r.ue();
        r.ue();
        r.bits(3); // frame_mbs_only, direct8x8, cropping
        assert_eq!(r.bits(1), Some(1), "vui present");
        assert_eq!(r.bits(8), Some(0), "8 vui flags off");
        assert_eq!(r.bits(1), Some(1), "bitstream_restriction_flag");
        r.bits(1);
        assert_eq!((r.ue(), r.ue(), r.ue(), r.ue()), (Some(2), Some(1), Some(16), Some(16)));
        assert_eq!(r.ue(), Some(0), "max_num_reorder_frames");
        assert_eq!(r.ue(), Some(1), "max_dec_frame_buffering");
    }
}
