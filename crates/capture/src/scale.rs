//! GPU downscaling of captured frames with the D3D11 video processor
//! (`ID3D11VideoDevice::CreateVideoProcessor` + `ID3D11VideoContext::VideoProcessorBlt`,
//! Microsoft Learn "ID3D11VideoContext::VideoProcessorBlt"). Used when the stream is smaller than
//! the captured display (the Desktop entry: a 2560x1440 monitor streamed to a 1920x1080 client).
//! BGRA in, BGRA out, both full-range RGB; no shaders involved.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::TRUE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::core::Interface;

use crate::Result;

/// Scales `in_w`x`in_h` BGRA textures to `out_w`x`out_h` (aspect handled by the caller).
pub struct Scaler {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    out: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    /// Input view of the last input texture (capture reuses one texture while the size is unchanged).
    input: Option<(usize, ID3D11VideoProcessorInputView)>,
    region: Option<(i32, i32, i32, i32)>,
    pub in_size: (u32, u32),
    pub out_size: (u32, u32),
}

impl Scaler {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, in_size: (u32, u32), out_size: (u32, u32)) -> Result<Self> {
        let vdev: ID3D11VideoDevice = device.cast()?;
        let vctx: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_size.0,
            InputHeight: in_size.1,
            OutputFrameRate: rate,
            OutputWidth: out_size.0,
            OutputHeight: out_size.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { vdev.CreateVideoProcessorEnumerator(&content)? };
        let processor = unsafe { vdev.CreateVideoProcessor(&enumerator, 0)? };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: out_size.0,
            Height: out_size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut out = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut out))? };
        let out = out.expect("CreateTexture2D returned no texture");
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let mut out_view = None;
        unsafe { vdev.CreateVideoProcessorOutputView(&out, &enumerator, &view_desc, Some(&mut out_view))? };
        // Plain scaling: no automatic processing (denoise, edge enhancement) by the driver.
        unsafe { vctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false) };
        Ok(Self {
            vdev,
            vctx,
            enumerator,
            processor,
            out,
            out_view: out_view.expect("CreateVideoProcessorOutputView returned no view"),
            input: None,
            region: None,
            in_size,
            out_size,
        })
    }

    /// Scales `input` (must be `in_size`) into the scaler's output texture and returns it.
    pub fn scale(&mut self, input: &ID3D11Texture2D) -> Result<&ID3D11Texture2D> {
        self.scale_region(input, None)
    }

    /// Like [`Scaler::scale`], but only the `src` rectangle (left, top, right, bottom in input pixels)
    /// of the input, fitted into the output with black bars. `None` = the whole input, stretched to
    /// the output (as `scale`).
    pub fn scale_region(&mut self, input: &ID3D11Texture2D, src: Option<(i32, i32, i32, i32)>) -> Result<&ID3D11Texture2D> {
        use windows::Win32::Foundation::RECT;
        if src != self.region {
            self.region = src;
            let (ow, oh) = (self.out_size.0 as i32, self.out_size.1 as i32);
            unsafe {
                match src {
                    Some((l, t, r, b)) => {
                        let (sw, sh) = ((r - l).max(1) as f64, (b - t).max(1) as f64);
                        let k = (ow as f64 / sw).min(oh as f64 / sh);
                        let (w, h) = ((sw * k).round() as i32, (sh * k).round() as i32);
                        let (x, y) = ((ow - w) / 2, (oh - h) / 2);
                        self.vctx.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&RECT { left: l, top: t, right: r, bottom: b }));
                        self.vctx.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&RECT { left: x, top: y, right: x + w, bottom: y + h }));
                        let black = windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_COLOR {
                            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_COLOR_0 {
                                RGBA: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 },
                            },
                        };
                        self.vctx.VideoProcessorSetOutputBackgroundColor(&self.processor, false, &black);
                    }
                    None => {
                        self.vctx.VideoProcessorSetStreamSourceRect(&self.processor, 0, false, None);
                        self.vctx.VideoProcessorSetStreamDestRect(&self.processor, 0, false, None);
                    }
                }
            }
        }
        let key = input.as_raw() as usize;
        if self.input.as_ref().is_none_or(|(k, _)| *k != key) {
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut view = None;
            unsafe { self.vdev.CreateVideoProcessorInputView(input, &self.enumerator, &desc, Some(&mut view))? };
            self.input = Some((key, view.expect("CreateVideoProcessorInputView returned no view")));
        }
        let view = self.input.as_ref().map(|(_, v)| v.clone());
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(view),
            ..Default::default()
        };
        let streams = [stream];
        let r = unsafe { self.vctx.VideoProcessorBlt(&self.processor, &self.out_view, 0, &streams) };
        // Release the reference held by the stream struct.
        let [mut s] = streams;
        unsafe { ManuallyDrop::drop(&mut s.pInputSurface) };
        r?;
        Ok(&self.out)
    }
}

/// Largest size with the aspect ratio of `src` that fits in `max` (never upscales), even numbers,
/// at least 2x2.
pub fn fit_within(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let s = (max.0 as f64 / src.0 as f64).min(max.1 as f64 / src.1 as f64).min(1.0);
    let w = ((src.0 as f64 * s).floor() as u32 & !1).max(2);
    let h = ((src.1 as f64 * s).floor() as u32 & !1).max(2);
    (w, h)
}

#[cfg(test)]
mod tests {
    use super::fit_within;

    #[test]
    fn fits_keeping_aspect() {
        assert_eq!(fit_within((2560, 1440), (1920, 1080)), (1920, 1080));
        assert_eq!(fit_within((2560, 1440), (2400, 1080)), (1920, 1080)); // phone: height limits
        assert_eq!(fit_within((2560, 1440), (3840, 2160)), (2560, 1440)); // no upscale
        assert_eq!(fit_within((3440, 1440), (1920, 1080)), (1920, 802)); // ultrawide
        assert_eq!(fit_within((1920, 1200), (1280, 720)), (1152, 720));
    }
}
