//! Display-independent AMF encoder benchmark: synthetic moving BGRA
//! textures on the default D3D11 adapter → `AmfEncoder` → Annex-B file.
//!
//! Used to compare codecs (H.264 vs HEVC) without a virtual display or
//! capture in the loop. Frames are submitted at the target frame rate so the
//! GPU runs at realistic clocks.
//!
//! ```text
//! cargo run -p veylith-encoder --release --example amf_bench -- --codec hevc --mode 3840x2160@60 --seconds 5 [--bitrate MBPS] [--force-idr-every N] [--out run/bench.hevc]
//! ```

use std::io::Write;
use std::time::{Duration, Instant};

use veylith_encoder::amf::AmfEncoder;
use veylith_encoder::{Codec, EncoderConfig, VideoEncoder};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::core::Interface;

/// Distinct frames cycled through (content scrolls between consecutive ones).
const FRAMES: usize = 16;

fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p).round() as usize]
}

fn pattern(w: u32, h: u32, t: u32) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let (sx, sy) = (x + t * 24, y + t * 12);
            // Smooth gradients + scrolling checker + per-block pseudo-noise.
            let block = ((sx / 32).wrapping_mul(2_654_435_761) ^ (sy / 32).wrapping_mul(40_503)) >> 24;
            let checker = if ((sx / 64) + (sy / 64)) % 2 == 0 { 40 } else { 0 };
            px[i] = ((sx / 4) as u8).wrapping_add(checker);
            px[i + 1] = ((sy / 3) as u8) ^ (block as u8 & 0x3f);
            px[i + 2] = (((sx + sy) / 5) as u8).wrapping_add(block as u8 >> 2);
            px[i + 3] = 255;
        }
    }
    px
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let (mut codec, mut w, mut h, mut fps, mut seconds, mut mbps) = (Codec::H264, 1920u32, 1080u32, 60u32, 5.0f64, 20.0f64);
    let mut out: Option<String> = None;
    let mut idr_every = 0u64;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().ok_or_else(|| anyhow::anyhow!("{a} needs a value"));
        match a.as_str() {
            "--codec" => {
                codec = match val()?.as_str() {
                    "h264" => Codec::H264,
                    "hevc" => Codec::Hevc,
                    c => anyhow::bail!("unknown codec {c}"),
                }
            }
            "--mode" => {
                let m = val()?;
                let (res, hz) = m.split_once('@').ok_or_else(|| anyhow::anyhow!("mode WxH@HZ"))?;
                let (a, b) = res.split_once('x').ok_or_else(|| anyhow::anyhow!("mode WxH@HZ"))?;
                (w, h, fps) = (a.parse()?, b.parse()?, hz.parse()?);
            }
            "--seconds" => seconds = val()?.parse()?,
            "--bitrate" => mbps = val()?.parse()?,
            "--out" => out = Some(val()?),
            "--force-idr-every" => idr_every = val()?.parse()?,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }

    let mut device: Option<ID3D11Device> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    let device = device.expect("device");
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }

    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut textures: Vec<ID3D11Texture2D> = Vec::with_capacity(FRAMES);
    for t in 0..FRAMES {
        let px = pattern(w, h, t as u32);
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr().cast(), SysMemPitch: w * 4, SysMemSlicePitch: 0 };
        let mut tex = None;
        unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut tex))? };
        textures.push(tex.expect("texture"));
    }

    let mut enc = AmfEncoder::new(
        &device,
        EncoderConfig { codec, width: w, height: h, fps, bitrate_bps: (mbps * 1e6) as u64, idr_interval_frames: fps * 10 },
    )?;
    let mut file = match &out {
        Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p)?)),
        None => None,
    };

    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let total = (seconds * fps as f64).round() as u64;
    let (mut enc_us, mut conv_us) = (Vec::new(), Vec::new());
    let (mut bytes, mut keys, mut idr_bytes, mut keys_with_ps) = (0u64, 0u64, Vec::new(), 0u64);
    let start = Instant::now();
    for i in 0..total {
        let due = start + interval * i as u32;
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        let force = idr_every > 0 && i > 0 && i % idr_every == 0;
        let ef = enc.encode(&textures[i as usize % FRAMES], i as i64 * 10_000_000 / fps as i64, force)?;
        if force && !ef.keyframe {
            println!("frame {i}: forced IDR was not a keyframe");
        }
        // Skip the first frame (driver warm-up) in latency stats.
        if i > 0 {
            enc_us.push(ef.encode_time.as_micros() as u64);
            conv_us.push(ef.convert_time.as_micros() as u64);
        }
        bytes += ef.data.len() as u64;
        if ef.keyframe {
            keys += 1;
            idr_bytes.push(ef.data.len());
            keys_with_ps += veylith_encoder::annexb::contains_parameter_sets(codec, &ef.data) as u64;
        }
        if let Some(f) = file.as_mut() {
            f.write_all(&ef.data)?;
        }
    }
    let secs = start.elapsed().as_secs_f64();
    if let Some(mut f) = file {
        f.flush()?;
    }
    println!(
        "{} {w}x{h}@{fps}: {total} frames in {secs:.2} s, {keys} keyframes ({keys_with_ps} with parameter sets; bytes {idr_bytes:?}), {:.2} Mbit/s",
        enc.name(),
        bytes as f64 * 8.0 / secs / 1e6
    );
    for (name, v) in [("convert (BGRA→NV12)", &mut conv_us), ("encode incl. convert", &mut enc_us)] {
        println!(
            "  {name:<22} p50 {:>6} us  p95 {:>6} us  p99 {:>6} us  max {:>6} us",
            pct(v, 0.5),
            pct(v, 0.95),
            pct(v, 0.99),
            pct(v, 1.0)
        );
    }
    Ok(())
}
