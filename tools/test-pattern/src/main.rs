//! Animated D3D11 test application.
//!
//! Opens a borderless window covering a given desktop rectangle and renders a
//! game-like flip-model swap chain:
//!
//! * a slowly cycling background colour,
//! * a white bar moving 8 px per frame,
//! * the frame counter encoded as 32 blocks in the top-left corner
//!   (bit i at x = 16 + 32 i, y = 16, 24×24 px, white = 1, MSB first),
//!   so a capture consumer can prove which frame it received.
//!
//! Usage: `test-pattern --rect X,Y,W,H [--seconds N]`
//! Esc or closing the window exits.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext1, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice,
    IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DispatchMessageW, IDC_ARROW, LoadCursorW,
    MSG, PM_REMOVE, PeekMessageW, PostQuitMessage, RegisterClassExW, TranslateMessage, WM_DESTROY,
    WM_KEYDOWN, WM_QUIT, WNDCLASSEXW, WS_EX_APPWINDOW, WS_POPUP, WS_VISIBLE,
};
use windows::core::{Interface, w};

const VK_ESCAPE: usize = 0x1B;

struct Args {
    rect: (i32, i32, i32, i32),
    seconds: Option<f64>,
    silent: bool,
}

fn parse_args() -> Result<Args> {
    let mut rect = None;
    let mut seconds = None;
    let mut silent = true;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--rect" => {
                let v: Vec<i32> = it
                    .next()
                    .context("--rect needs X,Y,W,H")?
                    .split(',')
                    .map(|s| s.trim().parse())
                    .collect::<std::result::Result<_, _>>()
                    .context("--rect values must be integers")?;
                if v.len() != 4 {
                    bail!("--rect needs X,Y,W,H");
                }
                rect = Some((v[0], v[1], v[2], v[3]));
            }
            "--beep" => silent = false,
            "--seconds" => seconds = Some(it.next().context("--seconds needs a value")?.parse()?),
            other => bail!("unknown argument {other}"),
        }
    }
    Ok(Args {
        rect: rect.context("--rect X,Y,W,H is required")?,
        seconds,
        silent,
    })
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_KEYDOWN if wparam.0 == VK_ESCAPE => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn hsv(h: f32) -> [f32; 4] {
    let h6 = (h.fract() * 6.0) as i32;
    let f = h.fract() * 6.0 - h6 as f32;
    let (v, p, q, t) = (0.6, 0.15, 0.6 - 0.45 * f, 0.15 + 0.45 * f);
    let (r, g, b) = match h6 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [r, g, b, 1.0]
}

/// A 1 s looping clip: 150 ms 880 Hz beep at -12 dBFS, then silence. Played with
/// PlaySoundW(SND_MEMORY | SND_ASYNC | SND_LOOP) so a streaming session always has
/// audible audio to check (the host captures this process tree's audio).
fn beep_wav() -> &'static [u8] {
    static WAV: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    WAV.get_or_init(|| {
        const RATE: u32 = 48_000;
        let mut pcm: Vec<u8> = Vec::with_capacity(RATE as usize * 4);
        for i in 0..RATE {
            let t = i as f32 / RATE as f32;
            let on = t < 0.15;
            // short fade in/out avoids clicks
            let env = if on { (t / 0.005).min(1.0).min((0.15 - t) / 0.005) } else { 0.0 };
            let v = (env * 0.25 * (2.0 * std::f32::consts::PI * 880.0 * t).sin() * 32767.0) as i16;
            pcm.extend_from_slice(&v.to_le_bytes());
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let mut w = Vec::with_capacity(44 + pcm.len());
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&RATE.to_le_bytes());
        w.extend_from_slice(&(RATE * 4).to_le_bytes());
        w.extend_from_slice(&4u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        w.extend_from_slice(&pcm);
        w
    })
}

fn main() -> Result<()> {
    let args = parse_args()?;
    if !args.silent {
        use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_LOOP, SND_MEMORY};
        unsafe {
            let _ = PlaySoundW(windows::core::PCWSTR(beep_wav().as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_LOOP);
        }
    }
    let (x, y, w, h) = args.rect;

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let instance = GetModuleHandleW(None)?;
        let class = w!("VeylithTestPattern");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH::default(),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            bail!("RegisterClassExW failed: {}", windows::core::Error::from_thread());
        }
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            class,
            w!("Veylith Test Pattern"),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )?;

        // D3D11 device on the default hardware adapter.
        let mut device: Option<ID3D11Device> = None;
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let device = device.context("no D3D11 device")?;
        let context: ID3D11DeviceContext1 = device.GetImmediateContext()?.cast()?;

        let dxgi_device: IDXGIDevice = device.cast()?;
        let factory: IDXGIFactory2 = dxgi_device.GetAdapter()?.GetParent()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w as u32,
            Height: h as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: DXGI_SWAP_CHAIN_FLAG(0).0 as u32,
            ..Default::default()
        };
        let swapchain: IDXGISwapChain1 =
            factory.CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)?;
        let back: ID3D11Texture2D = swapchain.GetBuffer(0)?;
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        device.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
        let rtv = rtv.context("no RTV")?;

        println!("READY pid={} rect={x},{y},{w},{h}", std::process::id());

        let noise = std::env::var("VEYLITH_TEST_NOISE").is_ok_and(|v| v == "1");
        let mut rng: u32 = 0x9E37_79B9;
        let mut rects: Vec<RECT> = Vec::with_capacity(1500);
        let start = Instant::now();
        let deadline = args.seconds.map(Duration::from_secs_f64);
        let mut frame: u32 = 0;
        let mut msg = MSG::default();
        'outer: loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if deadline.is_some_and(|d| start.elapsed() >= d) {
                break;
            }

            // Background.
            context.ClearView(&rtv, &hsv(frame as f32 / 600.0), None);
            // VEYLITH_TEST_NOISE=1 (encoder bitrate tests): random 8x8 blocks over the whole window, new
            // every frame, so the encoder needs its full bitrate.
            if noise {
                for g in 0..16 {
                    rects.clear();
                    for _ in 0..1500 {
                        rng ^= rng << 13; rng ^= rng >> 17; rng ^= rng << 5;
                        let rx = (rng % (w.max(8) as u32 / 8)) as i32 * 8;
                        let ry = ((rng >> 16) % (h.max(8) as u32 / 8)) as i32 * 8;
                        rects.push(RECT { left: rx, top: ry, right: rx + 8, bottom: ry + 8 });
                    }
                    context.ClearView(&rtv, &hsv(g as f32 / 16.0 + (frame % 7) as f32 / 7.0), Some(&rects));
                }
            }
            // Moving bar.
            let bx = ((frame as i64 * 8) % w as i64) as i32;
            let bar = [RECT { left: bx, top: 64, right: (bx + 64).min(w), bottom: h }];
            context.ClearView(&rtv, &[1.0, 1.0, 1.0, 1.0], Some(&bar));
            // Frame counter strip and bits.
            let strip = [RECT { left: 0, top: 0, right: 16 + 32 * 32, bottom: 56 }];
            context.ClearView(&rtv, &[0.1, 0.1, 0.1, 1.0], Some(&strip));
            let mut ones = Vec::with_capacity(32);
            let mut zeros = Vec::with_capacity(32);
            for i in 0..32 {
                let bit = (frame >> (31 - i)) & 1;
                let r = RECT { left: 16 + 32 * i, top: 16, right: 16 + 32 * i + 24, bottom: 40 };
                if bit == 1 { ones.push(r) } else { zeros.push(r) }
            }
            if !ones.is_empty() {
                context.ClearView(&rtv, &[1.0, 1.0, 1.0, 1.0], Some(&ones));
            }
            if !zeros.is_empty() {
                context.ClearView(&rtv, &[0.0, 0.0, 0.0, 1.0], Some(&zeros));
            }

            swapchain.Present(1, DXGI_PRESENT(0)).ok()?;
            frame = frame.wrapping_add(1);
        }
        // The launcher may have closed our stdout; never panic on exit.
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "EXIT frames={frame} seconds={:.2}", start.elapsed().as_secs_f64());
    }
    Ok(())
}
