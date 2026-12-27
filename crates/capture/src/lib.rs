//! Captures one Windows display through DXGI Desktop Duplication.
//!
//! Frames stay in GPU memory: each new desktop image is copied (GPU → GPU)
//! into a texture owned by this crate and the duplication frame is released
//! immediately, so DWM is never blocked by a slow consumer. The only CPU
//! readback path is [`DisplayCapture::read_frame_bgra`], used for verification
//! and debugging, never in the streaming pipeline.
//!
//! The calling process must be per-monitor DPI aware (v2) for
//! `DuplicateOutput1`; the host sets this at start-up.

use tracing::{debug, info, warn};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication,
    IDXGIResource,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::Interface;

pub mod pointer;
pub mod scale;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("no DXGI output named {0}")]
    OutputNotFound(String),
    #[error("Windows API error: {0}")]
    Windows(#[from] windows::core::Error),
}

pub type Result<T> = std::result::Result<T, CaptureError>;

/// Metadata of a captured frame. The pixels are in
/// [`DisplayCapture::frame_texture`].
#[derive(Debug, Clone, Copy)]
pub struct FrameInfo {
    /// QPC time at which DWM presented the frame.
    pub present_qpc: i64,
    /// QPC time at which this process got the frame.
    pub acquired_qpc: i64,
    /// Desktop updates folded into this frame (>1 means we missed frames).
    pub accumulated_frames: u32,
    /// Monotonic count of frames delivered by this capture.
    pub sequence: u64,
    /// Only the pointer moved or changed (with [`DisplayCapture::set_track_pointer`]); the frame
    /// texture is the previous image.
    pub pointer_only: bool,
}

impl FrameInfo {
    /// Time between DWM presenting the frame and us receiving it.
    pub fn capture_latency(&self, qpc_freq: i64) -> std::time::Duration {
        let ticks = (self.acquired_qpc - self.present_qpc).max(0);
        std::time::Duration::from_nanos((ticks as i128 * 1_000_000_000 / qpc_freq as i128) as u64)
    }
}

pub struct DisplayCapture {
    gdi_name: String,
    adapter_name: String,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    frame: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    qpc_freq: i64,
    sequence: u64,
    /// Since when recreating a lost duplication keeps failing (secure desktop:
    /// UAC prompt, lock screen). Retried for [`REDUPLICATE_GRACE`].
    dup_fail_since: Option<std::time::Instant>,
    /// Report pointer position/shape and pointer-only updates ([`pointer::PointerState`]).
    track_pointer: bool,
    pointer: pointer::PointerState,
    shape_buf: Vec<u8>,
}

/// How long a lost duplication may fail to come back before capture errors out.
const REDUPLICATE_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

pub fn qpc_now() -> i64 {
    let mut v = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut v);
    }
    v
}

pub fn qpc_frequency() -> i64 {
    let mut v = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut v);
    }
    v
}

fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

impl DisplayCapture {
    /// Opens Desktop Duplication on the output whose GDI device name is
    /// `gdi_name` (e.g. `\\.\DISPLAY9`). The D3D11 device is created on the
    /// adapter DXGI reports that output under, which for an indirect display
    /// is its render GPU.
    pub fn open(gdi_name: &str) -> Result<Self> {
        let (adapter, output) = find_output(gdi_name)?;
        let adapter_name = wide_to_string(&unsafe { adapter.GetDesc1()? }.Description);

        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = device.expect("D3D11CreateDevice returned no device");
        let context = context.expect("D3D11CreateDevice returned no context");
        // GPU thread priority 7 (the top of the relative range -7..7; IDXGIDevice::SetGPUThreadPriority,
        // learn.microsoft.com/windows/win32/api/dxgi/nf-dxgi-idxgidevice-setgputhreadpriority), as Sunshine does
        // for its capture device. The encoder shares this device. Best effort: logged, never fatal.
        match device.cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>().and_then(|d| unsafe { d.SetGPUThreadPriority(7) }) {
            Ok(()) => info!("GPU thread priority 7 set on the capture device"),
            Err(e) => warn!("could not set GPU thread priority on the capture device: {e}"),
        }
        // Encoders (AMF) may use the device from their own threads.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let desc = unsafe { output.GetDesc()? };
        let r = desc.DesktopCoordinates;
        info!(
            output = gdi_name,
            adapter = %adapter_name,
            desktop = ?(r.left, r.top, r.right, r.bottom),
            "opening desktop duplication"
        );

        let mut cap = Self {
            gdi_name: gdi_name.to_owned(),
            adapter_name,
            device,
            context,
            output,
            duplication: None,
            frame: None,
            width: (r.right - r.left) as u32,
            height: (r.bottom - r.top) as u32,
            qpc_freq: qpc_frequency(),
            sequence: 0,
            dup_fail_since: None,
            track_pointer: false,
            pointer: pointer::PointerState::default(),
            shape_buf: Vec::new(),
        };
        cap.duplicate()?;
        Ok(cap)
    }

    fn duplicate(&mut self) -> Result<()> {
        self.duplication = None;
        let dup = match self.output.cast::<IDXGIOutput5>() {
            Ok(o5) => unsafe { o5.DuplicateOutput1(&self.device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) },
            Err(_) => unsafe { self.output.DuplicateOutput(&self.device) },
        }?;
        let d = unsafe { dup.GetDesc() };
        debug!(
            width = d.ModeDesc.Width,
            height = d.ModeDesc.Height,
            format = d.ModeDesc.Format.0,
            in_system_memory = d.DesktopImageInSystemMemory.as_bool(),
            "duplication created"
        );
        if d.DesktopImageInSystemMemory.as_bool() {
            warn!("desktop image is in system memory; capture will not be zero-copy");
        }
        self.width = d.ModeDesc.Width;
        self.height = d.ModeDesc.Height;
        self.duplication = Some(dup);
        Ok(())
    }

    pub fn gdi_name(&self) -> &str {
        &self.gdi_name
    }
    /// Tracks the mouse pointer (Desktop streaming): see [`Self::pointer`].
    pub fn set_track_pointer(&mut self, on: bool) {
        self.track_pointer = on;
    }
    pub fn tracks_pointer(&self) -> bool {
        self.track_pointer
    }
    /// Latest pointer state (only updated while tracking).
    pub fn pointer(&self) -> &pointer::PointerState {
        &self.pointer
    }
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    pub fn qpc_freq(&self) -> i64 {
        self.qpc_freq
    }
    /// Latest captured frame (GPU texture, BGRA8), if any.
    pub fn frame_texture(&self) -> Option<&ID3D11Texture2D> {
        self.frame.as_ref()
    }

    /// Waits up to `timeout_ms` for a new desktop image. Returns `Ok(None)` on
    /// timeout, on cursor-only updates, and after transparently recreating a
    /// lost duplication (mode change, secure desktop, etc.).
    pub fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<FrameInfo>> {
        if self.duplication.is_none() {
            match self.duplicate() {
                Ok(()) => {
                    if let Some(t) = self.dup_fail_since.take() {
                        warn!(output = %self.gdi_name, after_ms = t.elapsed().as_millis() as u64, "desktop duplication is back");
                    }
                }
                Err(e) => {
                    let since = *self.dup_fail_since.get_or_insert_with(|| {
                        warn!(output = %self.gdi_name, "cannot recreate desktop duplication ({e}); retrying (secure desktop?)");
                        std::time::Instant::now()
                    });
                    if since.elapsed() >= REDUPLICATE_GRACE {
                        return Err(e);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(u64::from(timeout_ms.min(100))));
                    return Ok(None);
                }
            }
        }
        let dup = self.duplication.clone().expect("duplication exists");

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                warn!(output = %self.gdi_name, "desktop duplication access lost; recreating");
                self.duplication = None;
                self.frame = None;
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        }
        let acquired_qpc = qpc_now();
        let pointer_changed = self.track_pointer && info.LastMouseUpdateTime != 0 && self.update_pointer(&dup, &info);

        // LastPresentTime == 0 means only the cursor changed.
        let result = if info.LastPresentTime != 0 {
            let copied = resource
                .as_ref()
                .expect("AcquireNextFrame returned no resource")
                .cast::<ID3D11Texture2D>()
                .map_err(CaptureError::from)
                .and_then(|tex| self.copy_to_owned(&tex));
            copied.map(|()| {
                self.sequence += 1;
                Some(FrameInfo {
                    present_qpc: info.LastPresentTime,
                    acquired_qpc,
                    accumulated_frames: info.AccumulatedFrames,
                    sequence: self.sequence,
                    pointer_only: false,
                })
            })
        } else if pointer_changed && self.frame.is_some() {
            self.sequence += 1;
            Ok(Some(FrameInfo {
                present_qpc: info.LastMouseUpdateTime,
                acquired_qpc,
                accumulated_frames: 0,
                sequence: self.sequence,
                pointer_only: true,
            }))
        } else {
            Ok(None)
        };
        drop(resource);
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        result
    }

    /// Updates [`Self::pointer`] from a frame's info; returns whether anything visible changed.
    fn update_pointer(&mut self, dup: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) -> bool {
        let pos = info.PointerPosition;
        let visible = pos.Visible.as_bool();
        let mut changed = visible != self.pointer.visible
            || (visible && (pos.Position.x, pos.Position.y) != (self.pointer.x, self.pointer.y));
        self.pointer.visible = visible;
        if visible {
            self.pointer.x = pos.Position.x;
            self.pointer.y = pos.Position.y;
        }
        if info.PointerShapeBufferSize > 0 {
            self.shape_buf.resize(info.PointerShapeBufferSize as usize, 0);
            let mut needed = 0u32;
            let mut si = windows::Win32::Graphics::Dxgi::DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            let got = unsafe {
                dup.GetFramePointerShape(self.shape_buf.len() as u32, self.shape_buf.as_mut_ptr().cast(), &mut needed, &mut si)
            };
            match got {
                Ok(()) => {
                    tracing::debug!(kind = si.Type, w = si.Width, h = si.Height, pitch = si.Pitch, "pointer shape");
                    if let Some(shape) = pointer::convert_shape(si.Type, si.Width, si.Height, si.Pitch, &self.shape_buf) {
                        self.pointer.shape = Some(shape);
                        self.pointer.shape_version += 1;
                        changed = true;
                    }
                }
                Err(e) => warn!("GetFramePointerShape: {e}"),
            }
        }
        changed
    }

    fn copy_to_owned(&mut self, src: &ID3D11Texture2D) -> Result<()> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut src_desc) };
        let needs_new = match &self.frame {
            Some(t) => {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { t.GetDesc(&mut d) };
                d.Width != src_desc.Width || d.Height != src_desc.Height || d.Format != src_desc.Format
            }
            None => true,
        };
        if needs_new {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: src_desc.Width,
                Height: src_desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))? };
            self.frame = tex;
            self.width = src_desc.Width;
            self.height = src_desc.Height;
        }
        let dst = self.frame.as_ref().expect("frame texture exists");
        unsafe { self.context.CopyResource(dst, src) };
        Ok(())
    }

    /// Reads the latest frame back to system memory as tightly packed BGRA.
    /// **Verification/debug only**: this stalls the GPU pipeline.
    pub fn read_frame_bgra(&self) -> Result<Option<(Vec<u8>, u32, u32)>> {
        let Some(src) = &self.frame else {
            return Ok(None);
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        let staging = staging.expect("staging texture");
        unsafe { self.context.CopyResource(&staging, src) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let row = desc.Width as usize * 4;
        let mut out = vec![0u8; row * desc.Height as usize];
        for y in 0..desc.Height as usize {
            let src_row = unsafe {
                std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), row)
            };
            out[y * row..(y + 1) * row].copy_from_slice(src_row);
        }
        unsafe { self.context.Unmap(&staging, 0) };
        Ok(Some((out, desc.Width, desc.Height)))
    }
}

/// Finds the DXGI adapter and output for a GDI device name.
fn find_output(gdi_name: &str) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut seen = Vec::new();
    for a in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(a) }) else {
            break;
        };
        for o in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(o) }) else {
                break;
            };
            let desc = unsafe { output.GetDesc()? };
            let name = wide_to_string(&desc.DeviceName);
            if name.eq_ignore_ascii_case(gdi_name) {
                return Ok((adapter, output.cast()?));
            }
            seen.push(name);
        }
    }
    debug!(?seen, "DXGI outputs");
    Err(CaptureError::OutputNotFound(gdi_name.to_owned()))
}
