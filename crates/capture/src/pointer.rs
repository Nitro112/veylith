//! Mouse pointer for Desktop streaming. Desktop Duplication delivers frames *without* the pointer;
//! its position and shape come separately with each frame (`DXGI_OUTDUPL_FRAME_INFO::PointerPosition`,
//! `IDXGIOutputDuplication::GetFramePointerShape`, Microsoft Learn "Desktop Duplication API" and
//! "DXGI_OUTDUPL_POINTER_SHAPE_TYPE"). [`PointerOverlay`] draws it into a copy of the frame with a
//! textured quad (alpha blend); its shaders are compiled at runtime with `D3DCompile`
//! (d3dcompiler_47.dll, part of Windows).

use windows::Win32::Foundation::TRUE;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
    ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::{PCSTR, s};

use crate::Result;

/// Pointer shape as straight-alpha BGRA.
#[derive(Debug, Clone)]
pub struct PointerShape {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Latest pointer state reported by Desktop Duplication (position = top-left of the shape,
/// relative to the captured output).
#[derive(Debug, Clone, Default)]
pub struct PointerState {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub shape: Option<PointerShape>,
    /// Incremented whenever the shape changes.
    pub shape_version: u64,
}

/// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE` values.
pub const SHAPE_MONOCHROME: u32 = 1;
pub const SHAPE_COLOR: u32 = 2;
pub const SHAPE_MASKED_COLOR: u32 = 4;

/// Converts a duplication pointer shape buffer to straight-alpha BGRA.
/// Monochrome: 1 bpp AND mask (first half of the rows) + XOR mask (second half); masked color:
/// 32 bpp where alpha 0 = opaque colour, 0xFF = XOR with the screen. XOR ("invert") pixels cannot
/// be reproduced without reading the screen; they are drawn opaque black (the text I-beam).
pub fn convert_shape(kind: u32, width: u32, height: u32, pitch: u32, buf: &[u8]) -> Option<PointerShape> {
    let (w, h, p) = (width as usize, height as usize, pitch as usize);
    let mut out = vec![0u8; w * h.max(1) * 4];
    match kind {
        SHAPE_COLOR => {
            for y in 0..h {
                let row = buf.get(y * p..y * p + w * 4)?;
                out[y * w * 4..(y + 1) * w * 4].copy_from_slice(row);
            }
        }
        SHAPE_MASKED_COLOR => {
            for y in 0..h {
                for x in 0..w {
                    let i = y * p + x * 4;
                    let px = buf.get(i..i + 4)?;
                    let o = (y * w + x) * 4;
                    if px[3] == 0 {
                        out[o..o + 3].copy_from_slice(&px[..3]);
                        out[o + 3] = 0xFF;
                    } else if px[..3] != [0, 0, 0] {
                        out[o + 3] = 0xFF; // XOR with a non-zero colour: approximate as opaque black
                    }
                }
            }
        }
        SHAPE_MONOCHROME => {
            let h = h / 2; // the buffer holds the AND and the XOR mask
            out.truncate(w * h * 4);
            for y in 0..h {
                for x in 0..w {
                    let bit = |row: usize| buf.get(row * p + x / 8).map(|b| (b >> (7 - (x % 8))) & 1);
                    let (and, xor) = (bit(y)?, bit(y + h)?);
                    let o = (y * w + x) * 4;
                    match (and, xor) {
                        (0, 0) => out[o..o + 4].copy_from_slice(&[0, 0, 0, 0xFF]),
                        (0, 1) => out[o..o + 4].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]),
                        (1, 0) => {}                                                     // transparent
                        _ => out[o..o + 4].copy_from_slice(&[0, 0, 0, 0xFF]),            // invert
                    }
                }
            }
            return Some(PointerShape { width, height: h as u32, bgra: out });
        }
        _ => return None,
    }
    Some(PointerShape { width, height, bgra: out })
}

const HLSL: &str = r#"
cbuffer R : register(b0) { float4 rect; };
struct V { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
V vs(uint id : SV_VertexID) {
    float2 t = float2(id & 1, id >> 1);
    V o;
    o.pos = float4(lerp(rect.x, rect.z, t.x), lerp(rect.y, rect.w, t.y), 0, 1);
    o.uv = t;
    return o;
}
Texture2D tex : register(t0);
SamplerState smp : register(s0);
float4 ps(V i) : SV_Target { return tex.Sample(smp, i.uv); }
"#;

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let r = unsafe {
        D3DCompile(HLSL.as_ptr().cast(), HLSL.len(), s!("pointer.hlsl"), None, None, entry, target, 0, 0, &mut code, Some(&mut errors))
    };
    if let Err(e) = r {
        if let Some(err) = errors {
            let msg = unsafe { std::slice::from_raw_parts(err.GetBufferPointer() as *const u8, err.GetBufferSize()) };
            tracing::warn!("pointer shader: {}", String::from_utf8_lossy(msg));
        }
        return Err(e.into());
    }
    Ok(code.expect("D3DCompile returned no code"))
}

fn blob_bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

/// Draws the pointer into a copy of each frame.
pub struct PointerOverlay {
    device: ID3D11Device,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuf: ID3D11Buffer,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    out: Option<(ID3D11Texture2D, ID3D11RenderTargetView, u32, u32)>,
    shape: Option<(u64, ID3D11ShaderResourceView, u32, u32)>,
}

impl PointerOverlay {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let vsb = compile(s!("vs"), s!("vs_4_0"))?;
        let psb = compile(s!("ps"), s!("ps_4_0"))?;
        let mut vs = None;
        let mut ps = None;
        unsafe {
            device.CreateVertexShader(blob_bytes(&vsb), None, Some(&mut vs))?;
            device.CreatePixelShader(blob_bytes(&psb), None, Some(&mut ps))?;
        }
        let mut cbuf = None;
        let bd = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        unsafe { device.CreateBuffer(&bd, None, Some(&mut cbuf))? };
        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: TRUE,
            SrcBlend: D3D11_BLEND_SRC_ALPHA,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend = None;
        unsafe { device.CreateBlendState(&blend_desc, Some(&mut blend))? };
        let rd = D3D11_RASTERIZER_DESC { FillMode: D3D11_FILL_SOLID, CullMode: D3D11_CULL_NONE, DepthClipEnable: TRUE, ..Default::default() };
        let mut raster = None;
        unsafe { device.CreateRasterizerState(&rd, Some(&mut raster))? };
        let sd = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        unsafe { device.CreateSamplerState(&sd, Some(&mut sampler))? };
        Ok(Self {
            device: device.clone(),
            vs: vs.expect("vertex shader"),
            ps: ps.expect("pixel shader"),
            cbuf: cbuf.expect("constant buffer"),
            blend: blend.expect("blend state"),
            raster: raster.expect("rasterizer state"),
            sampler: sampler.expect("sampler"),
            out: None,
            shape: None,
        })
    }

    /// Copies `frame` and draws the pointer into the copy; returns the copy (or `frame` itself when
    /// the pointer is hidden or has no shape yet).
    pub fn compose<'a>(
        &'a mut self,
        context: &ID3D11DeviceContext,
        frame: &'a ID3D11Texture2D,
        pointer: &PointerState,
    ) -> Result<&'a ID3D11Texture2D> {
        tracing::trace!(visible = pointer.visible, x = pointer.x, y = pointer.y, has_shape = pointer.shape.is_some(), "pointer compose");
        let Some(shape) = pointer.shape.as_ref().filter(|_| pointer.visible) else { return Ok(frame) };
        let mut fd = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.GetDesc(&mut fd) };
        if self.out.as_ref().is_none_or(|(_, _, w, h)| (*w, *h) != (fd.Width, fd.Height)) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: fd.Width,
                Height: fd.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: fd.Format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                ..Default::default()
            };
            let mut tex = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
            let tex = tex.expect("pointer output texture");
            let mut rtv = None;
            unsafe { self.device.CreateRenderTargetView(&tex, None, Some(&mut rtv))? };
            self.out = Some((tex, rtv.expect("render target view"), fd.Width, fd.Height));
        }
        if self.shape.as_ref().is_none_or(|(v, ..)| *v != pointer.shape_version) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: shape.width.max(1),
                Height: shape.height.max(1),
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let data = D3D11_SUBRESOURCE_DATA { pSysMem: shape.bgra.as_ptr().cast(), SysMemPitch: shape.width * 4, SysMemSlicePitch: 0 };
            let mut tex = None;
            unsafe { self.device.CreateTexture2D(&desc, Some(&data), Some(&mut tex))? };
            let mut srv = None;
            unsafe { self.device.CreateShaderResourceView(&tex.expect("pointer texture"), None, Some(&mut srv))? };
            self.shape = Some((pointer.shape_version, srv.expect("pointer view"), shape.width, shape.height));
        }
        let (out, rtv, w, h) = self.out.as_ref().expect("output");
        let (_, srv, sw, sh) = self.shape.as_ref().expect("shape");
        let (w, h) = (*w as f32, *h as f32);
        let x0 = pointer.x as f32 / w * 2.0 - 1.0;
        let x1 = (pointer.x + *sw as i32) as f32 / w * 2.0 - 1.0;
        let y0 = 1.0 - pointer.y as f32 / h * 2.0;
        let y1 = 1.0 - (pointer.y + *sh as i32) as f32 / h * 2.0;
        let rect = [x0, y0, x1, y1];
        unsafe {
            context.CopyResource(out, frame);
            context.UpdateSubresource(&self.cbuf, 0, None, rect.as_ptr().cast(), 0, 0);
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            context.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
            context.RSSetState(&self.raster);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0 }]));
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            context.PSSetShader(&self.ps, None);
            context.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.Draw(4, 0);
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_masks() {
        // 8x1 pointer: AND row then XOR row (1 byte each, pitch 1).
        // pixels: 0 opaque black (and0 xor0), 1 white (0,1), 2 transparent (1,0), 3 invert (1,1).
        let and = 0b0011_1111u8; // px0,1 -> and 0; px2..7 -> and 1
        let xor = 0b0101_0000u8; // px1 and px3 -> xor 1
        let s = convert_shape(SHAPE_MONOCHROME, 8, 2, 1, &[and, xor]).unwrap();
        assert_eq!((s.width, s.height), (8, 1));
        assert_eq!(&s.bgra[0..4], &[0, 0, 0, 255]);
        assert_eq!(&s.bgra[4..8], &[255, 255, 255, 255]);
        assert_eq!(&s.bgra[8..12], &[0, 0, 0, 0]);
        assert_eq!(&s.bgra[12..16], &[0, 0, 0, 255]);
    }

    #[test]
    fn masked_color() {
        let px = [10u8, 20, 30, 0, 0, 0, 0, 0xFF, 5, 5, 5, 0xFF];
        let s = convert_shape(SHAPE_MASKED_COLOR, 3, 1, 12, &px).unwrap();
        assert_eq!(&s.bgra[0..4], &[10, 20, 30, 255]); // opaque colour
        assert_eq!(&s.bgra[4..8], &[0, 0, 0, 0]); // XOR with 0 = unchanged screen
        assert_eq!(&s.bgra[8..12], &[0, 0, 0, 255]); // XOR approximation
    }
}
