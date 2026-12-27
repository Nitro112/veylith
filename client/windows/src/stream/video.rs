//! Hardware video decoding and presentation.
//!
//! Decoding: a Media Foundation video decoder MFT (H.264: Microsoft's `CLSID_MSH264DecoderMFT`; HEVC:
//! the first synchronous decoder `MFTEnumEx` finds), given our D3D11 device through an
//! `IMFDXGIDeviceManager` (`MFT_MESSAGE_SET_D3D_MANAGER`) so it decodes with DXVA into D3D11
//! textures, with `CODECAPI_AVLowLatencyMode` on (no output reordering delay). References:
//! learn.microsoft.com "H.264 Video Decoder", "Supporting Direct3D 11 Video Decoding in Media
//! Foundation", "Basic MFT Processing Model" (ProcessInput/ProcessOutput, MF_E_TRANSFORM_NEED_MORE_INPUT,
//! MF_E_TRANSFORM_STREAM_CHANGE). Output samples carry an `IMFDXGIBuffer` (texture array + subresource).
//!
//! Presenting: the D3D11 video processor (`VideoProcessorBlt`, as the host's scaler in
//! crates/capture/src/scale.rs) converts NV12 (BT.709, limited range) into the flip-model swap
//! chain's back buffer, scaled to fit the window with black bars (output background colour).

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HWND, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::core::{GUID, Interface};

/// A decoded picture: a texture (array) slice owned by the decoder; valid until the next decode.
pub struct Picture {
    tex: ID3D11Texture2D,
    slice: u32,
    _sample: IMFSample,
}

pub struct Video {
    device: ID3D11Device,
    swap: IDXGISwapChain1,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    processor: Option<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    out_view: Option<ID3D11VideoProcessorOutputView>,
    in_views: Vec<(usize, u32, ID3D11VideoProcessorInputView)>,
    decoder: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    provides_samples: bool,
    out_buffer_size: u32,
    stream_size: (u32, u32),
    win: (u32, u32),
    last: Option<Picture>,
    ts: i64,
    frame_dur: i64,
}

// The D3D and MF objects are used from the video thread only (created on the UI thread, then moved).
unsafe impl Send for Video {}

fn subtype(codec: &str) -> GUID {
    if codec == "hevc" { MFVideoFormat_HEVC } else { MFVideoFormat_H264 }
}

/// PCI vendor id of the default adapter (the one the decoder uses), e.g. 0x8086 = Intel.
pub fn gpu_vendor() -> Option<u32> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        Some(desc.VendorId)
    }
}

/// A synchronous HEVC decoder MFT is registered (Microsoft's comes with "HEVC Video Extensions").
pub fn hevc_decoder_available() -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        find_decoder(MFVideoFormat_HEVC).is_ok()
    }
}

unsafe fn find_decoder(sub: GUID) -> Result<IMFTransform> {
    if sub == MFVideoFormat_H264 {
        return Ok(unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)? });
    }
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: sub };
    let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    unsafe {
        MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, Some(&input), None, &mut acts, &mut n)?;
    }
    if n == 0 || acts.is_null() {
        bail!("no decoder registered");
    }
    let list = unsafe { std::slice::from_raw_parts_mut(acts, n as usize) };
    let mut found = None;
    for a in list.iter_mut() {
        if let Some(act) = a.take() {
            if found.is_none() {
                found = unsafe { act.ActivateObject::<IMFTransform>() }.ok();
            }
        }
    }
    unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(acts as *const _)) };
    found.context("could not create the decoder")
}

impl Video {
    pub fn new(hwnd: isize, win: (u32, u32), codec: &str, stream_size: (u32, u32), fps: u32) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;

            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.context("no D3D11 device")?;
            let context: ID3D11DeviceContext = context.context("no D3D11 context")?;
            // The decoder uses the device from its own threads.
            let mt: ID3D11Multithread = device.cast()?;
            let _ = mt.SetMultithreadProtected(true);
            let dxgi_dev: IDXGIDevice1 = device.cast()?;
            let _ = dxgi_dev.SetMaximumFrameLatency(1);

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.context("no DXGI device manager")?;
            manager.ResetDevice(&device, token)?;

            let decoder = find_decoder(subtype(codec)).with_context(|| format!("no {codec} decoder"))?;
            let attrs = decoder.GetAttributes()?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                bail!("the {codec} decoder does not support Direct3D 11");
            }
            let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            decoder.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, ((stream_size.0 as u64) << 32) | stream_size.1 as u64)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, ((fps.max(1) as u64) << 32) | 1)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            decoder.SetInputType(0, &input, 0)?;
            set_nv12_output(&decoder)?;
            decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let info = decoder.GetOutputStreamInfo(0)?;
            let provides_samples =
                info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;

            // Swap chain on the stream window.
            let adapter = dxgi_dev.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: win.0.max(1),
                Height: win.1.max(1),
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
                Stereo: false.into(),
            };
            let swap = factory.CreateSwapChainForHwnd(&device, HWND(hwnd as *mut _), &desc, None, None)?;
            // Alt+Enter is handled by the app (borderless full screen), not DXGI.
            let _ = factory.MakeWindowAssociation(HWND(hwnd as *mut _), DXGI_MWA_NO_ALT_ENTER);

            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = context.cast()?;
            tracing::info!(codec, provides_samples, size = ?stream_size, "decoder ready (Media Foundation, D3D11)");
            Ok(Self {
                device,
                swap,
                vdev,
                vctx,
                processor: None,
                out_view: None,
                in_views: Vec::new(),
                decoder,
                _manager: manager,
                provides_samples,
                out_buffer_size: info.cbSize,
                stream_size,
                win,
                last: None,
                ts: 0,
                frame_dur: 10_000_000 / fps.max(1) as i64,
            })
        }
    }

    /// Feeds one access unit (Annex B); returns the newest decoded picture, if any.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
        unsafe {
            let buf = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(self.ts)?;
            sample.SetSampleDuration(self.frame_dur)?;
            self.ts += self.frame_dur;

            let mut newest = None;
            loop {
                match self.decoder.ProcessInput(0, &sample, 0) {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        // Drain first, then retry.
                        match self.drain()? {
                            Some(p) => newest = Some(p),
                            None => bail!("decoder neither accepts input nor gives output"),
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            if let Some(p) = self.drain()? {
                newest = Some(p);
            }
            Ok(newest)
        }
    }

    /// Takes every available output picture; returns the last.
    unsafe fn drain(&mut self) -> Result<Option<Picture>> {
        let mut newest = None;
        loop {
            let own = if self.provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample()? };
                let b = unsafe { MFCreateMemoryBuffer(self.out_buffer_size.max(1))? };
                unsafe { s.AddBuffer(&b)? };
                Some(s)
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(own), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0u32;
            let r = unsafe { self.decoder.ProcessOutput(0, &mut out, &mut status) };
            let [mut o] = out;
            let sample = unsafe { ManuallyDrop::take(&mut o.pSample) };
            unsafe { ManuallyDrop::drop(&mut o.pEvents) };
            match r {
                Ok(()) => {
                    let sample = sample.context("decoder gave no sample")?;
                    let buf = unsafe { sample.GetBufferByIndex(0)? };
                    let dxgi: IMFDXGIBuffer = buf.cast().context("decoder output is not a D3D11 texture")?;
                    let mut tex: Option<ID3D11Texture2D> = None;
                    unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut *mut core::ffi::c_void)? };
                    let slice = unsafe { dxgi.GetSubresourceIndex()? };
                    newest = Some(Picture { tex: tex.context("no texture")?, slice, _sample: sample });
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(newest),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    unsafe { set_nv12_output(&self.decoder)? };
                    let info = unsafe { self.decoder.GetOutputStreamInfo(0)? };
                    self.out_buffer_size = info.cbSize;
                    // New output textures: views must be recreated.
                    self.in_views.clear();
                    self.processor = None;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub fn resize(&mut self, win: (u32, u32)) -> Result<()> {
        if win == self.win {
            return Ok(());
        }
        self.out_view = None;
        unsafe { self.swap.ResizeBuffers(0, win.0, win.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))? };
        self.win = win;
        self.processor = None;
        self.in_views.clear();
        self.redraw();
        Ok(())
    }

    /// Presents the last picture again (window resized or uncovered).
    pub fn redraw(&mut self) {
        if let Some(p) = self.last.take() {
            let _ = self.blit(&p);
            self.last = Some(p);
        }
    }

    pub fn present(&mut self, pic: &Picture) -> Result<()> {
        self.blit(pic)?;
        self.last = Some(Picture { tex: pic.tex.clone(), slice: pic.slice, _sample: pic._sample.clone() });
        Ok(())
    }

    fn blit(&mut self, pic: &Picture) -> Result<()> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            pic.tex.GetDesc(&mut desc);
            let in_size = (desc.Width, desc.Height);
            if self.processor.is_none() {
                let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
                let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: in_size.0,
                    InputHeight: in_size.1,
                    OutputFrameRate: rate,
                    OutputWidth: self.win.0,
                    OutputHeight: self.win.1,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let e = self.vdev.CreateVideoProcessorEnumerator(&content)?;
                let p = self.vdev.CreateVideoProcessor(&e, 0)?;
                self.vctx.VideoProcessorSetStreamAutoProcessingMode(&p, 0, false);
                self.vctx.VideoProcessorSetStreamFrameFormat(&p, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                // Input: YCbCr BT.709, studio range (16-235); output: full-range RGB.
                let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
                let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                self.vctx.VideoProcessorSetStreamColorSpace(&p, 0, &input_cs);
                self.vctx.VideoProcessorSetOutputColorSpace(&p, &output_cs);
                let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } } };
                self.vctx.VideoProcessorSetOutputBackgroundColor(&p, false, &black);
                self.processor = Some((e, p));
                self.out_view = None;
                self.in_views.clear();
            }
            let (enumerator, processor) = self.processor.clone().unwrap();
            if self.out_view.is_none() {
                let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
                let vd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
                };
                let mut v = None;
                self.vdev.CreateVideoProcessorOutputView(&back, &enumerator, &vd, Some(&mut v))?;
                self.out_view = v;
            }
            let key = pic.tex.as_raw() as usize;
            let view = match self.in_views.iter().find(|(k, s, _)| *k == key && *s == pic.slice) {
                Some((_, _, v)) => v.clone(),
                None => {
                    let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: pic.slice } },
                    };
                    let mut v = None;
                    self.vdev.CreateVideoProcessorInputView(&pic.tex, &enumerator, &d, Some(&mut v))?;
                    let v = v.context("no input view")?;
                    if self.in_views.len() > 64 {
                        self.in_views.clear();
                    }
                    self.in_views.push((key, pic.slice, v.clone()));
                    v
                }
            };
            // The decoded area (textures can be padded, e.g. 1088 lines), fitted into the window.
            let (sw, sh) = (self.stream_size.0.min(in_size.0), self.stream_size.1.min(in_size.1));
            let src = RECT { left: 0, top: 0, right: sw as i32, bottom: sh as i32 };
            let dst = fit_rect((sw, sh), self.win);
            self.vctx.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            self.vctx.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            self.vctx.VideoProcessorSetOutputTargetRect(&processor, false, None);
            let stream = D3D11_VIDEO_PROCESSOR_STREAM { Enable: TRUE, pInputSurface: ManuallyDrop::new(Some(view)), ..Default::default() };
            let streams = [stream];
            let r = self.vctx.VideoProcessorBlt(&processor, self.out_view.as_ref().unwrap(), 0, &streams);
            let [mut s] = streams;
            ManuallyDrop::drop(&mut s.pInputSurface);
            r?;
            self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
            let _ = &self.device;
        }
        Ok(())
    }
}

unsafe fn set_nv12_output(decoder: &IMFTransform) -> Result<()> {
    let mut i = 0;
    loop {
        let t = unsafe { decoder.GetOutputAvailableType(0, i) }.context("the decoder offers no NV12 output")?;
        if unsafe { t.GetGUID(&MF_MT_SUBTYPE)? } == MFVideoFormat_NV12 {
            unsafe { decoder.SetOutputType(0, &t, 0)? };
            return Ok(());
        }
        i += 1;
    }
}

/// `src` scaled to fit `win`, centred (letterbox / pillarbox).
fn fit_rect(src: (u32, u32), win: (u32, u32)) -> RECT {
    let s = (win.0 as f64 / src.0.max(1) as f64).min(win.1 as f64 / src.1.max(1) as f64);
    let (w, h) = ((src.0 as f64 * s).round() as i32, (src.1 as f64 * s).round() as i32);
    let (x, y) = ((win.0 as i32 - w) / 2, (win.1 as i32 - h) / 2);
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

#[cfg(test)]
mod tests {
    #[test]
    fn letterbox() {
        let r = super::fit_rect((1920, 1080), (2560, 1600));
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 80, 2560, 1520));
        let r = super::fit_rect((1920, 1080), (1920, 1080));
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1920, 1080));
    }
}
