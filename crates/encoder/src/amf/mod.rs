//! AMD AMF H.264 / HEVC encoder taking D3D11 textures directly (no CPU copies).
//!
//! Pipeline: captured BGRA texture → `CreateSurfaceFromDX11Native` (wraps,
//! no copy) → AMF VideoConverter BGRA→NV12 (GPU) → AMF VCE/VCN H.264 or HEVC
//! encoder (ultra-low-latency usage) → Annex-B bitstream in an AMFBuffer.
//!
//! Property names and enum values are transcribed from the AMF SDK headers
//! (`amf/public/include/components/VideoEncoderVCE.h` for H.264,
//! `VideoEncoderHEVC.h` for HEVC, `ColorSpace.h` for colour enums); the HEVC
//! component uses its own `Hevc*`-prefixed property names (see `hevc_init`).
//!
//! The encoder works synchronously: `encode` submits one frame and waits for
//! its output. With ULL usage there is no reordering, so this adds no
//! latency and guarantees the input texture is no longer read when `encode`
//! returns (the capture can overwrite it afterwards).

pub mod ffi;

use std::ffi::c_void;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{Interface, s, w};

use self::ffi::*;
use crate::{Codec, EncodedFrame, EncoderConfig, EncoderError, Result, VideoEncoder};

fn check(what: &str, r: AMF_RESULT) -> Result<()> {
    if r == AMF_OK {
        Ok(())
    } else {
        Err(EncoderError::Backend(format!("{what} failed: {} ({r})", result_name(r))))
    }
}

fn wstr(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Owned AMF interface pointer released on drop.
struct Ref<T: AmfObject>(*mut T);
impl<T: AmfObject> Ref<T> {
    fn ptr(&self) -> *mut T {
        self.0
    }
}
impl<T: AmfObject> Drop for Ref<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { T::release(self.0) };
        }
    }
}

trait AmfObject {
    unsafe fn release(p: *mut Self);
}
macro_rules! amf_object {
    ($t:ty) => {
        impl AmfObject for $t {
            unsafe fn release(p: *mut Self) {
                unsafe { ((*(*p).vtbl).base.Release)(p) };
            }
        }
    };
}
amf_object!(AMFContext);
amf_object!(AMFComponent);
amf_object!(AMFSurface);
amf_object!(AMFData);
amf_object!(AMFBuffer);

unsafe fn set_prop(c: *mut AMFComponent, name: &str, v: AMFVariantStruct) -> Result<()> {
    let n = wstr(name);
    check(&format!("SetProperty({name})"), unsafe { ((*(*c).vtbl).base.SetProperty)(c, n.as_ptr(), v) })
}

/// Sets a property, logging instead of failing (for optional tuning knobs
/// some hardware generations don't support).
unsafe fn set_prop_opt(c: *mut AMFComponent, name: &str, v: AMFVariantStruct) {
    if let Err(e) = unsafe { set_prop(c, name, v) } {
        warn!("optional AMF property not applied: {e}");
    }
}

/// H.264 (AMFVideoEncoderVCE_AVC) static properties, VideoEncoderVCE.h.
unsafe fn h264_init(enc: *mut AMFComponent, config: &EncoderConfig) -> Result<()> {
    let (w, h) = (config.width as i32, config.height as i32);
    unsafe {
        // Usage must be set first: it resets the other parameters.
        set_prop(enc, "Usage", AMFVariantStruct::int64(1))?; // ULTRA_LOW_LATENCY
        set_prop(enc, "Profile", AMFVariantStruct::int64(100))?; // HIGH
        set_prop(enc, "FrameSize", AMFVariantStruct::size(w, h))?;
        set_prop(enc, "FrameRate", AMFVariantStruct::rate(config.fps, 1))?;
        set_prop(enc, "RateControlMethod", AMFVariantStruct::int64(1))?; // CBR
        set_prop(enc, "TargetBitrate", AMFVariantStruct::int64(config.bitrate_bps as i64))?;
        set_prop(enc, "PeakBitrate", AMFVariantStruct::int64(config.bitrate_bps as i64))?;
        // VBV of one frame interval bounds frame size spikes (≈ queueing delay on the wire).
        set_prop_opt(enc, "VBVBufferSize", AMFVariantStruct::int64((config.bitrate_bps / config.fps as u64) as i64));
        set_prop_opt(enc, "InitialVBVBufferFullness", AMFVariantStruct::int64(64));
        set_prop_opt(enc, "FillerDataEnable", AMFVariantStruct::bool(false));
        set_prop_opt(enc, "QualityPreset", AMFVariantStruct::int64(1)); // SPEED
        set_prop_opt(enc, "BPicturesPattern", AMFVariantStruct::int64(0));
        // One reference frame: lets the SPS declare max_dec_frame_buffering=1
        // so TV decoders hold nothing back (see sps.rs).
        set_prop_opt(enc, "MaxNumRefFrames", AMFVariantStruct::int64(1));
        set_prop_opt(enc, "LowLatencyInternal", AMFVariantStruct::bool(true));
        set_prop_opt(enc, "IDRPeriod", AMFVariantStruct::int64(config.idr_interval_frames as i64));
        set_prop_opt(enc, "HeaderInsertionSpacing", AMFVariantStruct::int64(config.idr_interval_frames as i64));
        set_prop_opt(enc, "EnforceHRD", AMFVariantStruct::bool(false));
        set_prop_opt(enc, "QueryTimeout", AMFVariantStruct::int64(50));
        // BT.709 limited range in the VUI, matching the converter output.
        set_prop_opt(enc, "OutColorProfile", AMFVariantStruct::int64(1));
        set_prop_opt(enc, "OutColorTransferChar", AMFVariantStruct::int64(1));
        set_prop_opt(enc, "OutColorPrimaries", AMFVariantStruct::int64(1));
    }
    Ok(())
}

/// HEVC (AMFVideoEncoderHW_HEVC) static properties. Every name and value is
/// from `VideoEncoderHEVC.h` (line refs in comments). The HEVC component has
/// no B-frame property at all (no `BPicturesPattern` equivalent), so its
/// output is I/P only; ULL usage plus one reference frame keeps the decoder
/// side free of reordering.
unsafe fn hevc_init(enc: *mut AMFComponent, config: &EncoderConfig) -> Result<()> {
    let (w, h) = (config.width as i32, config.height as i32);
    let gop = config.idr_interval_frames.max(1) as i64;
    unsafe {
        // Usage must be set first: it resets the other parameters (:156, enum :41 ULTRA_LOW_LATENCY = 1).
        set_prop(enc, "HevcUsage", AMFVariantStruct::int64(1))?;
        set_prop(enc, "HevcProfile", AMFVariantStruct::int64(1))?; // :157, :50 MAIN
        set_prop_opt(enc, "HevcTier", AMFVariantStruct::int64(0)); // :158, :56 MAIN tier
        // Left alone, AMF declares level 5.2 even at 1080p60 (measured); a
        // TV decoder may size buffers by (or reject) the declared level, so
        // declare the lowest level that fits (:159, AMF_LEVEL_* :60-74).
        if let Some(level) = hevc_min_level(config) {
            set_prop_opt(enc, "HevcProfileLevel", AMFVariantStruct::int64(level as i64));
        }
        set_prop(enc, "HevcFrameSize", AMFVariantStruct::size(w, h))?; // :154
        set_prop(enc, "HevcFrameRate", AMFVariantStruct::rate(config.fps, 1))?; // :220
        set_prop(enc, "HevcRateControlMethod", AMFVariantStruct::int64(3))?; // :182, :83 CBR = 3
        set_prop(enc, "HevcTargetBitrate", AMFVariantStruct::int64(config.bitrate_bps as i64))?; // :224
        set_prop(enc, "HevcPeakBitrate", AMFVariantStruct::int64(config.bitrate_bps as i64))?; // :225
        // VBV of one frame interval bounds frame size spikes, as for H.264.
        set_prop_opt(enc, "HevcVBVBufferSize", AMFVariantStruct::int64((config.bitrate_bps / config.fps as u64) as i64)); // :184
        set_prop_opt(enc, "HevcInitialVBVBufferFullness", AMFVariantStruct::int64(64)); // :185
        set_prop_opt(enc, "HevcFillerDataEnable", AMFVariantStruct::bool(false)); // :223
        set_prop_opt(enc, "HevcEnforceHRD", AMFVariantStruct::bool(false)); // :222
        set_prop_opt(enc, "HevcQualityPreset", AMFVariantStruct::int64(10)); // :163, :109 SPEED = 10
        set_prop_opt(enc, "HevcMaxNumRefFrames", AMFVariantStruct::int64(1)); // :162
        set_prop_opt(enc, "LowLatencyInternal", AMFVariantStruct::bool(true)); // :166 (same name as H.264)
        // Periodic IDR safety net: one GOP per IDR, GOP = idr interval.
        set_prop_opt(enc, "HevcGOPSize", AMFVariantStruct::int64(gop)); // :175
        set_prop_opt(enc, "HevcGOPSPerIDR", AMFVariantStruct::int64(1)); // :174
        // VPS/SPS/PPS before every IDR (:178, :117 IDR_ALIGNED = 2).
        set_prop_opt(enc, "HevcHeaderInsertionMode", AMFVariantStruct::int64(2));
        set_prop_opt(enc, "HevcQueryTimeout", AMFVariantStruct::int64(50)); // :250
        // BT.709 limited range in the VUI, matching the converter output
        // (:209-211; ColorSpace.h:47 PROFILE_709 = 1, :64 PRIMARIES_BT709 = 1,
        // :83 TRANSFER_BT709 = 1; :169/:129 NOMINAL_RANGE_STUDIO = 0).
        set_prop_opt(enc, "HevcOutColorProfile", AMFVariantStruct::int64(1));
        set_prop_opt(enc, "HevcOutColorTransferChar", AMFVariantStruct::int64(1));
        set_prop_opt(enc, "HevcOutColorPrimaries", AMFVariantStruct::int64(1));
        set_prop_opt(enc, "HevcNominalRange", AMFVariantStruct::int64(0));
    }
    Ok(())
}

/// Lowest HEVC Main-tier level (`general_level_idc` = 30 × level, the
/// AMF_LEVEL_* encoding) whose limits fit the stream: ITU-T H.265 Table A.8
/// (MaxLumaPs, Main-tier MaxBR in 1000 bit/s with CpbVclFactor 1000) and
/// Table A.9 (MaxLumaSr). `None` if even level 6.2 is exceeded.
fn hevc_min_level(c: &EncoderConfig) -> Option<u32> {
    // (level_idc, MaxLumaPs, MaxLumaSr, MaxBR kbit/s)
    const LEVELS: &[(u32, u64, u64, u64)] = &[
        (30, 36_864, 552_960, 128),
        (60, 122_880, 3_686_400, 1_500),
        (63, 245_760, 7_372_800, 3_000),
        (90, 552_960, 16_588_800, 6_000),
        (93, 983_040, 33_177_600, 10_000),
        (120, 2_228_224, 66_846_720, 12_000),
        (123, 2_228_224, 133_693_440, 20_000),
        (150, 8_912_896, 267_386_880, 25_000),
        (153, 8_912_896, 534_773_760, 40_000),
        (156, 8_912_896, 1_069_547_520, 60_000),
        (180, 35_651_584, 1_069_547_520, 60_000),
        (183, 35_651_584, 2_139_095_040, 120_000),
        (186, 35_651_584, 4_278_190_080, 240_000),
    ];
    let ps = c.width as u64 * c.height as u64;
    let sr = ps * c.fps as u64;
    let kbps = c.bitrate_bps.div_ceil(1000);
    // Each dimension must also be ≤ sqrt(8 × MaxLumaPs) (A.4.1).
    let max_dim = c.width.max(c.height) as u64;
    LEVELS
        .iter()
        .find(|&&(_, max_ps, max_sr, max_br)| {
            ps <= max_ps && sr <= max_sr && kbps <= max_br && max_dim * max_dim <= 8 * max_ps
        })
        .map(|&(idc, ..)| idc)
}

pub struct AmfEncoder {
    // Released explicitly in Drop: components, then context, then the DLL.
    encoder: Option<Ref<AMFComponent>>,
    converter: Option<Ref<AMFComponent>>,
    context: Option<Ref<AMFContext>>,
    _device: ID3D11Device,
    module: HMODULE,
    config: EncoderConfig,
    frames: u64,
}

// SAFETY: AMF objects are used from one thread at a time (the encoder is
// moved, never shared); the AMF runtime is thread-safe for that use.
unsafe impl Send for AmfEncoder {}

impl AmfEncoder {
    /// Creates an encoder on the given D3D11 device, which must be the device
    /// that owns the textures passed to [`encode`](VideoEncoder::encode).
    pub fn new(device: &ID3D11Device, config: EncoderConfig) -> Result<Self> {
        unsafe {
            let module = LoadLibraryW(w!("amfrt64.dll"))
                .map_err(|e| EncoderError::Unavailable(format!("amfrt64.dll not loadable: {e}")))?;
            let result = Self::init(module, device, config);
            if result.is_err() {
                let _ = FreeLibrary(module);
            }
            result
        }
    }

    unsafe fn init(module: HMODULE, device: &ID3D11Device, config: EncoderConfig) -> Result<Self> {
        unsafe {
            let query: AMFQueryVersion_Fn = std::mem::transmute(
                GetProcAddress(module, s!("AMFQueryVersion"))
                    .ok_or_else(|| EncoderError::Unavailable("AMFQueryVersion missing".into()))?,
            );
            let init: AMFInit_Fn = std::mem::transmute(
                GetProcAddress(module, s!("AMFInit"))
                    .ok_or_else(|| EncoderError::Unavailable("AMFInit missing".into()))?,
            );
            let mut runtime_version = 0u64;
            check("AMFQueryVersion", query(&mut runtime_version))?;
            info!(
                runtime = format!(
                    "{}.{}.{}.{}",
                    runtime_version >> 48,
                    (runtime_version >> 32) & 0xffff,
                    (runtime_version >> 16) & 0xffff,
                    runtime_version & 0xffff
                ),
                "AMF runtime"
            );

            let mut factory: *mut AMFFactory = std::ptr::null_mut();
            check("AMFInit", init(AMF_FULL_VERSION, &mut factory))?;
            let fvt = &*(*factory).vtbl;

            let mut ctx: *mut AMFContext = std::ptr::null_mut();
            check("CreateContext", (fvt.CreateContext)(factory, &mut ctx))?;
            let context = Ref(ctx);
            check(
                "InitDX11",
                ((*(*ctx).vtbl).InitDX11)(ctx, device.as_raw(), AMF_DX11_0),
            )?;

            // Encoder.
            let component = match config.codec {
                Codec::H264 => "AMFVideoEncoderVCE_AVC", // VideoEncoderVCE.h:45
                Codec::Hevc => "AMFVideoEncoderHW_HEVC", // VideoEncoderHEVC.h:35 (AMFVideoEncoder_HEVC)
            };
            let mut enc: *mut AMFComponent = std::ptr::null_mut();
            let id = wstr(component);
            check(&format!("CreateComponent({component})"), (fvt.CreateComponent)(factory, ctx, id.as_ptr(), &mut enc))?;
            let encoder = Ref(enc);

            let (w, h) = (config.width as i32, config.height as i32);
            match config.codec {
                Codec::H264 => h264_init(enc, &config)?,
                Codec::Hevc => hevc_init(enc, &config)?,
            }

            check("encoder Init(NV12)", ((*(*enc).vtbl).Init)(enc, AMF_SURFACE_NV12, w, h))?;
            // GPU colour converter BGRA → NV12.
            let mut conv: *mut AMFComponent = std::ptr::null_mut();
            let cid = wstr("AMFVideoConverter");
            check("CreateComponent(AMFVideoConverter)", (fvt.CreateComponent)(factory, ctx, cid.as_ptr(), &mut conv))?;
            let converter = Ref(conv);
            set_prop(conv, "OutputFormat", AMFVariantStruct::int64(AMF_SURFACE_NV12 as i64))?;
            set_prop(conv, "MemoryType", AMFVariantStruct::int64(AMF_MEMORY_DX11 as i64))?;
            set_prop(conv, "OutputSize", AMFVariantStruct::size(w, h))?;
            set_prop_opt(conv, "ColorProfile", AMFVariantStruct::int64(1)); // BT.709 studio
            check("converter Init(BGRA)", ((*(*conv).vtbl).Init)(conv, AMF_SURFACE_BGRA, w, h))?;

            info!(
                width = w, height = h, fps = config.fps, bitrate = config.bitrate_bps,
                codec = ?config.codec,
                "AMF encoder ready (ULL, CBR, BGRA→NV12 on GPU)"
            );
            Ok(Self {
                encoder: Some(encoder),
                converter: Some(converter),
                context: Some(context),
                _device: device.clone(),
                module,
                config,
                frames: 0,
            })
        }
    }

    /// Submits data to a component and waits for one output.
    unsafe fn process(c: *mut AMFComponent, input: *mut AMFData, what: &str) -> Result<Ref<AMFData>> {
        unsafe {
            let vt = &*(*c).vtbl;
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let r = (vt.SubmitInput)(c, input);
                if r == AMF_OK || r == AMF_NEED_MORE_INPUT {
                    break;
                }
                if r != AMF_INPUT_FULL || Instant::now() > deadline {
                    check(&format!("{what} SubmitInput"), r)?;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            loop {
                let mut out: *mut AMFData = std::ptr::null_mut();
                let r = (vt.QueryOutput)(c, &mut out);
                if r == AMF_OK && !out.is_null() {
                    return Ok(Ref(out));
                }
                if !out.is_null() {
                    drop(Ref(out));
                }
                if (r != AMF_OK && r != AMF_REPEAT) || Instant::now() > deadline {
                    return Err(EncoderError::Backend(format!(
                        "{what} QueryOutput: {} ({r})",
                        result_name(r)
                    )));
                }
                std::thread::sleep(Duration::from_micros(100));
            }
        }
    }
}

impl VideoEncoder for AmfEncoder {
    /// Target/peak bitrate and VBV size on the live encoder. AMF_Video_Encode_API.md and
    /// AMF_Video_Encode_HEVC_API.md (AMF SDK `amf/doc`), section 2.2.2 "Dynamic Properties": changes
    /// "will be flushed to encoder only before the next Submit() call"; these three are not in the
    /// static-parameter tables (Annex A Table 4). The HEVC doc requires peak >= target, so the peak is
    /// set first when raising and last when lowering. Measured on hardware.
    fn set_bitrate(&mut self, bitrate_bps: u64) -> Result<()> {
        let enc = self.encoder.as_ref().expect("live encoder").ptr();
        let (target, peak, vbv) = match self.config.codec {
            Codec::H264 => ("TargetBitrate", "PeakBitrate", "VBVBufferSize"),
            Codec::Hevc => ("HevcTargetBitrate", "HevcPeakBitrate", "HevcVBVBufferSize"),
        };
        let b = bitrate_bps as i64;
        let vbv_bits = (bitrate_bps / self.config.fps.max(1) as u64) as i64;
        unsafe {
            if bitrate_bps > self.config.bitrate_bps {
                set_prop(enc, peak, AMFVariantStruct::int64(b))?;
                set_prop(enc, target, AMFVariantStruct::int64(b))?;
            } else {
                set_prop(enc, target, AMFVariantStruct::int64(b))?;
                set_prop(enc, peak, AMFVariantStruct::int64(b))?;
            }
            set_prop_opt(enc, vbv, AMFVariantStruct::int64(vbv_bits));
        }
        self.config.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn name(&self) -> &str {
        match self.config.codec {
            Codec::H264 => "amf-h264",
            Codec::Hevc => "amf-hevc",
        }
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn encode(&mut self, texture: &ID3D11Texture2D, pts_100ns: i64, force_idr: bool) -> Result<EncodedFrame> {
        let start = Instant::now();
        unsafe {
            let ctx = self.context.as_ref().expect("live context").ptr();
            let mut surf: *mut AMFSurface = std::ptr::null_mut();
            check(
                "CreateSurfaceFromDX11Native",
                ((*(*ctx).vtbl).CreateSurfaceFromDX11Native)(ctx, texture.as_raw(), &mut surf, std::ptr::null_mut()),
            )?;
            let surface = Ref(surf);
            ((*(*surf).vtbl).data.SetPts)(surf, pts_100ns);

            let nv12 = match &self.converter {
                Some(conv) => Self::process(conv.ptr(), surface.ptr() as *mut AMFData, "converter")?,
                None => {
                    ((*(*surf).vtbl).base.Acquire)(surf);
                    Ref(surf as *mut AMFData)
                }
            };
            let converted = start.elapsed();

            let first = self.frames == 0;
            let hevc = self.config.codec == Codec::Hevc;
            if force_idr || first {
                let d = nv12.ptr();
                let set = (*(*d).vtbl).base.SetProperty;
                let props: &[(&str, AMFVariantStruct)] = if hevc {
                    &[
                        // VideoEncoderHEVC.h:257 (:93 PICTURE_TYPE_IDR = 2), :259 (VPS+SPS+PPS)
                        ("HevcForcePictureType", AMFVariantStruct::int64(2)),
                        ("HevcInsertHeader", AMFVariantStruct::bool(true)),
                    ]
                } else {
                    &[
                        ("ForcePictureType", AMFVariantStruct::int64(2)), // IDR
                        ("InsertSPS", AMFVariantStruct::bool(true)),
                        ("InsertPPS", AMFVariantStruct::bool(true)),
                    ]
                };
                for &(name, v) in props {
                    let n = wstr(name);
                    check(&format!("surface SetProperty({name})"), set(d, n.as_ptr(), v))?;
                }
            }

            let out = Self::process(self.encoder.as_ref().expect("live encoder").ptr(), nv12.ptr(), "encoder")?;
            let encoded = start.elapsed();

            // Output is an AMFBuffer.
            let mut buf: *mut c_void = std::ptr::null_mut();
            check(
                "QueryInterface(AMFBuffer)",
                ((*(*out.ptr()).vtbl).base.QueryInterface)(out.ptr(), &IID_AMF_BUFFER, &mut buf),
            )?;
            let buffer = Ref(buf as *mut AMFBuffer);
            let bvt = &*(*buffer.ptr()).vtbl;
            let size = (bvt.GetSize)(buffer.ptr());
            let native = (bvt.GetNative)(buffer.ptr()) as *const u8;
            let mut data = std::slice::from_raw_parts(native, size).to_vec();
            // Signal "no reordering" so decoders output each frame at once
            // (H.264 only; AMF's HEVC SPS already signals it, measured).
            if !hevc && crate::annexb::contains_sps_pps(&data) {
                match crate::sps::patch_access_unit(&data) {
                    Some(p) => data = p,
                    None => warn!("could not rewrite SPS for low-latency decoding; sending original"),
                }
            }

            let mut v = AMFVariantStruct::empty();
            // VideoEncoderVCE.h OutputDataType / VideoEncoderHEVC.h:271
            // HevcOutputDataType; IDR = 0 in both enums (HEVC :100).
            let n = wstr(if hevc { "HevcOutputDataType" } else { "OutputDataType" });
            let keyframe = if (bvt.base.GetProperty)(buffer.ptr(), n.as_ptr(), &mut v) == AMF_OK
                && v.type_ == AMF_VARIANT_INT64
            {
                v.value.int64_value == 0
            } else {
                crate::annexb::contains_keyframe(self.config.codec, &data)
            };
            let pts = (bvt.data.GetPts)(buffer.ptr());

            self.frames += 1;
            if self.frames <= 3 || keyframe {
                debug!(frame = self.frames, bytes = data.len(), keyframe, "encoded");
            }
            Ok(EncodedFrame {
                data,
                keyframe,
                pts_100ns: pts,
                convert_time: converted,
                encode_time: encoded,
            })
        }
    }
}

impl Drop for AmfEncoder {
    fn drop(&mut self) {
        unsafe {
            for c in [self.converter.take(), self.encoder.take()].into_iter().flatten() {
                ((*(*c.ptr()).vtbl).Terminate)(c.ptr());
                drop(c);
            }
            if let Some(ctx) = self.context.take() {
                ((*(*ctx.ptr()).vtbl).Terminate)(ctx.ptr());
                drop(ctx);
            }
            let _ = FreeLibrary(self.module);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(width: u32, height: u32, fps: u32, mbps: u64) -> EncoderConfig {
        EncoderConfig { codec: Codec::Hevc, width, height, fps, bitrate_bps: mbps * 1_000_000, idr_interval_frames: 600 }
    }

    #[test]
    fn hevc_levels() {
        assert_eq!(hevc_min_level(&cfg(1920, 1080, 60, 20)), Some(123)); // 4.1
        assert_eq!(hevc_min_level(&cfg(1920, 1080, 30, 10)), Some(120)); // 4
        assert_eq!(hevc_min_level(&cfg(1920, 1080, 60, 30)), Some(153)); // bitrate → 5.1
        assert_eq!(hevc_min_level(&cfg(2560, 1440, 60, 20)), Some(150)); // 5
        assert_eq!(hevc_min_level(&cfg(3840, 2160, 60, 40)), Some(153)); // 5.1
        assert_eq!(hevc_min_level(&cfg(3840, 2160, 120, 50)), Some(156)); // 5.2
        assert_eq!(hevc_min_level(&cfg(3840, 2160, 60, 500)), None);
    }
}
