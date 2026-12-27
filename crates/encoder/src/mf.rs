//! Media Foundation hardware H.264 / HEVC encoder: the vendor-neutral fallback for GPUs without an AMF
//! runtime (NVIDIA, Intel). NVIDIA and Intel drivers ship hardware encoder MFTs; so does AMD (used to
//! test this path on AMD hardware with `VEYLITH_ENCODER=mf`).
//!
//! Pipeline: captured BGRA texture → D3D11 video processor BGRA→NV12 (BT.709 limited range, on the
//! GPU) → `MFCreateDXGISurfaceBuffer` (wraps the texture, no copy) → hardware encoder MFT on the
//! same D3D11 device (`MFT_MESSAGE_SET_D3D_MANAGER`) → Annex-B bitstream.
//!
//! Sources (Microsoft Learn): "Hardware MFTs" (async MFTs need `MF_TRANSFORM_ASYNC_UNLOCK`, are
//! driven by `METransformNeedInput` / `METransformHaveOutput` events and provide their own output
//! samples), "Basic MFT Processing Model" (output type before input type for encoders, then
//! `MFT_MESSAGE_NOTIFY_BEGIN_STREAMING` / `START_OF_STREAM`), "MFTEnum2" (`MFT_ENUM_ADAPTER_LUID`
//! restricts the enumeration to one adapter), "H.264 Video Encoder" and "H.265 / HEVC Video
//! Encoder" (output type attributes; the encoder emits an Annex-B byte stream), "Codec API
//! Properties" (`CODECAPI_AVLowLatencyMode` VT_BOOL, `AVEncCommonRateControlMode`,
//! `AVEncCommonMeanBitRate`, `AVEncCommonBufferSize`, `AVEncMPVGOPSize`,
//! `AVEncMPVDefaultBPictureCount`, `AVEncVideoMaxNumRefFrame`, `AVEncCommonQualityVsSpeed` and
//! `AVEncVideoForceKeyFrame`, all VT_UI4), "ID3D11VideoContext1::VideoProcessorSetOutputColorSpace1".
//! Bindings: windows-rs 0.101 `Win32::Media::MediaFoundation`.
//!
//! Like the AMF backend, `encode` submits one frame and waits for its output (low-latency mode,
//! no B-frames: one access unit per input). Lower latency tuning per vendor (NVENC directly) is
//! future work that needs testers with that hardware.

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use windows::Win32::Foundation::{LUID, TRUE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT_NV12,
    DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use crate::{Codec, EncodedFrame, EncoderConfig, EncoderError, Result, VideoEncoder};

/// How long one encode may wait for the MFT (same limit as the AMF backend).
const ENCODE_TIMEOUT: Duration = Duration::from_millis(500);
/// NV12 input textures used in turn (the MFT may still hold the previous sample briefly).
const POOL: usize = 2;

fn ui4(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: v },
            }),
        },
    }
}

fn vbool(v: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { boolVal: if v { VARIANT_TRUE } else { Default::default() } },
            }),
        },
    }
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

/// Sets a codec property, logging instead of failing (encoders differ in what they support).
unsafe fn set_codec_opt(api: &ICodecAPI, name: &str, key: &GUID, v: VARIANT) {
    if let Err(e) = unsafe { api.SetValue(key, &v) } {
        warn!("optional encoder property {name} not applied: {e}");
    }
}

/// BGRA → NV12 with the D3D11 video processor.
struct Converter {
    vctx: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    enumerator: ID3D11VideoProcessorEnumerator,
    vdev: ID3D11VideoDevice,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    input: Option<(usize, ID3D11VideoProcessorInputView)>,
}

impl Converter {
    fn new(device: &ID3D11Device, w: u32, h: u32, fps: u32) -> Result<Self> {
        unsafe {
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = device.GetImmediateContext()?.cast()?;
            let rate = DXGI_RATIONAL { Numerator: fps.max(1), Denominator: 1 };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: w,
                InputHeight: h,
                OutputFrameRate: rate,
                OutputWidth: w,
                OutputHeight: h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = vdev.CreateVideoProcessorEnumerator(&content)?;
            let processor = vdev.CreateVideoProcessor(&enumerator, 0)?;
            vctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            match vctx.cast::<ID3D11VideoContext1>() {
                Ok(v1) => {
                    v1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                    v1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
                }
                Err(e) => warn!("ID3D11VideoContext1 unavailable ({e}); NV12 colour space left at the driver default"),
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut outputs = Vec::new();
            for _ in 0..POOL {
                let mut tex = None;
                device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                let tex = tex.expect("CreateTexture2D returned no texture");
                let mut view = None;
                vdev.CreateVideoProcessorOutputView(&tex, &enumerator, &view_desc, Some(&mut view))?;
                outputs.push((tex, view.expect("no output view")));
            }
            Ok(Self { vctx, processor, enumerator, vdev, outputs, input: None })
        }
    }

    fn convert(&mut self, input: &ID3D11Texture2D, slot: usize) -> Result<ID3D11Texture2D> {
        unsafe {
            let key = input.as_raw() as usize;
            if self.input.as_ref().is_none_or(|(k, _)| *k != key) {
                let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
                };
                let mut view = None;
                self.vdev.CreateVideoProcessorInputView(input, &self.enumerator, &desc, Some(&mut view))?;
                self.input = Some((key, view.expect("no input view")));
            }
            let view = self.input.as_ref().map(|(_, v)| v.clone());
            let streams = [D3D11_VIDEO_PROCESSOR_STREAM { Enable: TRUE, pInputSurface: ManuallyDrop::new(view), ..Default::default() }];
            let (tex, out_view) = &self.outputs[slot];
            let r = self.vctx.VideoProcessorBlt(&self.processor, out_view, 0, &streams);
            let [mut s] = streams;
            ManuallyDrop::drop(&mut s.pInputSurface);
            r?;
            Ok(tex.clone())
        }
    }
}

pub struct MfEncoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec_api: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    converter: Converter,
    config: EncoderConfig,
    name: String,
    provides_samples: bool,
    output_size: u32,
    /// `METransformNeedInput` events not yet answered with an input sample.
    need_input: u32,
    /// `METransformHaveOutput` events not yet collected.
    have_output: u32,
    /// Parameter sets from the output type, prepended to keyframes that lack them.
    sequence_header: Vec<u8>,
    frames: u64,
}

// The MFT and the D3D11 objects are used from one thread at a time (the stream thread); the device
// has multithread protection enabled by the capture crate.
unsafe impl Send for MfEncoder {}

impl MfEncoder {
    /// Creates a hardware encoder on the adapter of `device`, which must own the textures passed to
    /// [`encode`](VideoEncoder::encode).
    pub fn new(device: &ID3D11Device, config: EncoderConfig) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            let r = Self::init(device, config);
            if r.is_err() {
                let _ = MFShutdown();
            }
            r
        }
    }

    unsafe fn init(device: &ID3D11Device, config: EncoderConfig) -> Result<Self> {
        unsafe {
            let subtype = match config.codec {
                Codec::H264 => MFVideoFormat_H264,
                Codec::Hevc => MFVideoFormat_HEVC,
            };
            let luid: LUID = device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid;
            let (activate, name) = find_encoder(subtype, luid)?;
            let transform: IMFTransform = activate.ActivateObject()?;
            let attrs = transform.GetAttributes()?;
            // Hardware MFTs are asynchronous and locked until the client opts in ("Hardware MFTs").
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err(EncoderError::Unsupported(format!("{name} is not D3D11-aware")));
            }
            let events: IMFMediaEventGenerator = transform.cast()?;

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.expect("MFCreateDXGIDeviceManager returned no manager");
            manager.ResetDevice(device, token)?;
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            let codec_api: Option<ICodecAPI> = transform.cast().ok();
            if let Some(api) = &codec_api {
                // Rate control first: some encoders reset dependent properties when it changes.
                set_codec_opt(api, "AVEncCommonRateControlMode", &CODECAPI_AVEncCommonRateControlMode, ui4(eAVEncCommonRateControlMode_CBR.0 as u32));
                set_codec_opt(api, "AVEncCommonMeanBitRate", &CODECAPI_AVEncCommonMeanBitRate, ui4(config.bitrate_bps.min(u32::MAX as u64) as u32));
                // VBV of one frame interval, as on AMF: bounds frame size spikes.
                set_codec_opt(api, "AVEncCommonBufferSize", &CODECAPI_AVEncCommonBufferSize, ui4((config.bitrate_bps / config.fps.max(1) as u64).min(u32::MAX as u64) as u32));
                set_codec_opt(api, "AVLowLatencyMode", &CODECAPI_AVLowLatencyMode, vbool(true));
                set_codec_opt(api, "AVEncMPVDefaultBPictureCount", &CODECAPI_AVEncMPVDefaultBPictureCount, ui4(0));
                set_codec_opt(api, "AVEncMPVGOPSize", &CODECAPI_AVEncMPVGOPSize, ui4(config.idr_interval_frames));
                set_codec_opt(api, "AVEncVideoMaxNumRefFrame", &CODECAPI_AVEncVideoMaxNumRefFrame, ui4(1));
                set_codec_opt(api, "AVEncCommonQualityVsSpeed", &CODECAPI_AVEncCommonQualityVsSpeed, ui4(0)); // fastest
            } else {
                warn!("{name}: no ICodecAPI; using its default rate control");
            }

            let (w, h) = (config.width, config.height);
            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps.min(u32::MAX as u64) as u32)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(config.fps, 1))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            let profile = match config.codec {
                Codec::H264 => eAVEncH264VProfile_High.0 as u32,
                Codec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            // BT.709 limited range, matching the converter (signalled in the VUI where the encoder honours it).
            let _ = out.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = out.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = out.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let _ = out.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            transform.SetOutputType(0, &out, 0)?;

            let inp = MFCreateMediaType()?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(config.fps, 1))?;
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform.SetInputType(0, &inp, 0)?;

            let info = transform.GetOutputStreamInfo(0)?;
            let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            let sequence_header = transform
                .GetOutputCurrentType(0)
                .ok()
                .and_then(|t| blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER))
                .unwrap_or_default();

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let converter = Converter::new(device, w, h, config.fps)?;
            info!(
                encoder = %name, width = w, height = h, fps = config.fps, bitrate = config.bitrate_bps,
                codec = ?config.codec, rate_control = codec_api.is_some(),
                "Media Foundation encoder ready (low latency, CBR, BGRA→NV12 on GPU)"
            );
            Ok(Self {
                transform,
                events,
                codec_api,
                _manager: manager,
                converter,
                config,
                name: format!("Media Foundation ({name})"),
                provides_samples,
                output_size: info.cbSize.max(1 << 20),
                need_input: 0,
                have_output: 0,
                sequence_header,
                frames: 0,
            })
        }
    }

    /// Drains pending MFT events without waiting.
    fn poll_events(&mut self) -> Result<()> {
        loop {
            match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let ty = unsafe { ev.GetType()? };
                    if ty == METransformNeedInput.0 as u32 {
                        self.need_input += 1;
                    } else if ty == METransformHaveOutput.0 as u32 {
                        self.have_output += 1;
                    } else if ty == MEError.0 as u32 {
                        let status = unsafe { ev.GetStatus() }.unwrap_or_default();
                        return Err(EncoderError::Backend(format!("MFT error event: {status:?}")));
                    }
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn wait_for(&mut self, deadline: Instant, ready: impl Fn(&Self) -> bool, what: &str) -> Result<()> {
        loop {
            self.poll_events()?;
            if ready(self) {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(EncoderError::Backend(format!("{}: timed out waiting for {what}", self.name)));
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    fn take_output(&mut self) -> Result<(Vec<u8>, bool)> {
        unsafe {
            let own_sample = if self.provides_samples {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                Some(s)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(own_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let [mut b] = buffers;
            let sample = ManuallyDrop::take(&mut b.pSample);
            drop(ManuallyDrop::take(&mut b.pEvents));
            if let Err(e) = r {
                if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    // The encoder renegotiated its output type: accept the first offered type.
                    let t = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &t, 0)?;
                    if let Some(h) = blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER) {
                        self.sequence_header = h;
                    }
                }
                return Err(e.into());
            }
            let sample = sample.ok_or_else(|| EncoderError::Backend("ProcessOutput gave no sample".into()))?;
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            buf.Unlock()?;
            Ok((data, keyframe))
        }
    }
}

/// First hardware encoder for `subtype` on the adapter `luid` (merit order, `MFT_ENUM_FLAG_SORTANDFILTER`).
unsafe fn find_encoder(subtype: GUID, luid: LUID) -> Result<(IMFActivate, String)> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.expect("MFCreateAttributes returned nothing");
        let luid_bytes: [u8; 8] = std::mem::transmute(luid);
        attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid_bytes)?;
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &attrs,
            &mut list,
            &mut count,
        )?;
        let mut found: Vec<IMFActivate> = Vec::new();
        if !list.is_null() {
            for i in 0..count as usize {
                if let Some(a) = (*list.add(i)).take() {
                    found.push(a);
                }
            }
            CoTaskMemFree(Some(list as *const _));
        }
        let first = found
            .into_iter()
            .next()
            .ok_or_else(|| EncoderError::Unavailable(format!("no hardware {subtype:?} encoder MFT on this GPU")))?;
        let name = string_attr(&first, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "hardware encoder".into());
        Ok((first, name))
    }
}

unsafe fn string_attr(a: &IMFActivate, key: &GUID) -> Option<String> {
    unsafe {
        let len = a.GetStringLength(key).ok()?;
        let mut buf = vec![0u16; len as usize + 1];
        a.GetString(key, &mut buf, None).ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

unsafe fn blob(t: &IMFMediaType, key: &GUID) -> Option<Vec<u8>> {
    unsafe {
        let len = t.GetBlobSize(key).ok()?;
        let mut v = vec![0u8; len as usize];
        t.GetBlob(key, &mut v, None).ok()?;
        (!v.is_empty()).then_some(v)
    }
}

impl VideoEncoder for MfEncoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn encode(&mut self, texture: &ID3D11Texture2D, pts_100ns: i64, force_idr: bool) -> Result<EncodedFrame> {
        let start = Instant::now();
        let deadline = start + ENCODE_TIMEOUT;
        let slot = (self.frames % POOL as u64) as usize;
        let nv12 = self.converter.convert(texture, slot)?;
        let convert_time = start.elapsed();
        if force_idr && let Some(api) = &self.codec_api {
            unsafe { set_codec_opt(api, "AVEncVideoForceKeyFrame", &CODECAPI_AVEncVideoForceKeyFrame, ui4(1)) };
        }
        self.wait_for(deadline, |s| s.need_input > 0, "input request")?;
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12, 0, false)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_100ns)?;
            sample.SetSampleDuration(10_000_000 / self.config.fps.max(1) as i64)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        self.need_input -= 1;
        self.wait_for(deadline, |s| s.have_output > 0, "output")?;
        self.have_output -= 1;
        let (mut data, flagged) = self.take_output()?;
        // Hardware MFTs pad CBR output with filler NAL units (measured: ~92 % of a 20 Mbit/s stream of a
        // static picture); AMF has filler off. Drop them so the stream only carries picture data.
        if let Some(stripped) = crate::annexb::strip_filler(self.config.codec, &data) {
            data = stripped;
        }
        let keyframe = flagged || crate::annexb::contains_keyframe(self.config.codec, &data);
        if keyframe && !self.sequence_header.is_empty() && !crate::annexb::contains_parameter_sets(self.config.codec, &data) {
            let mut au = self.sequence_header.clone();
            au.extend_from_slice(&data);
            data = au;
        }
        // Same SPS rewrite as AMF: tells TV decoders not to hold frames back for reordering (sps.rs).
        if self.config.codec == Codec::H264 && crate::annexb::contains_sps_pps(&data) {
            if let Some(patched) = crate::sps::patch_access_unit(&data) {
                data = patched;
            }
        }
        if self.frames == 0 {
            info!(bytes = data.len(), keyframe, "first Media Foundation access unit");
        }
        self.frames += 1;
        Ok(EncodedFrame { data, keyframe, pts_100ns, convert_time, encode_time: start.elapsed() })
    }

    fn set_bitrate(&mut self, bitrate_bps: u64) -> Result<()> {
        let api = self.codec_api.as_ref().ok_or_else(|| EncoderError::Backend("no ICodecAPI".into()))?;
        let bps = bitrate_bps.min(u32::MAX as u64) as u32;
        unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &ui4(bps)) }
            .map_err(|e| EncoderError::Backend(format!("bitrate change refused: {e}")))?;
        let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonBufferSize, &ui4(bps / self.config.fps.max(1))) };
        self.config.bitrate_bps = bitrate_bps;
        Ok(())
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = MFShutdown();
        }
    }
}

