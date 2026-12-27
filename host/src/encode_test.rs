//! `veylith-host encode-test`: virtual display → capture → pacing → AMF H.264 or
//! HEVC → elementary stream file, with latency statistics.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use veylith_display::DisplayMode;
use veylith_encoder::{Codec, EncoderConfig};
use tracing::info;

use crate::pacer::{Decision, FramePacer};
use crate::platform;
use crate::testbed::{App, Testbed};

pub struct Options {
    pub mode: DisplayMode,
    pub codec: Codec,
    pub seconds: f64,
    pub bitrate_mbps: f64,
    pub out: PathBuf,
    pub app: App,
    /// (seconds into the run, Mbit/s): live bitrate change via `set_bitrate` (bitrate per second is printed).
    pub bitrate_at: Option<(f64, f64)>,
}

#[derive(Default)]
pub struct Stats {
    pub encode_us: Vec<u64>,
    pub convert_us: Vec<u64>,
    pub capture_to_bitstream_us: Vec<u64>,
    pub bytes: u64,
    pub keyframes: u64,
    pub frames: u64,
    pub captured: u64,
    pub first_capture: Option<f64>,
}

pub fn pct(v: &mut [u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[((v.len() - 1) as f64 * p).round() as usize]
}

impl Stats {
    pub fn print(&mut self, seconds: f64) {
        let fps = self.frames as f64 / seconds;
        let mbps = self.bytes as f64 * 8.0 / seconds / 1e6;
        println!("captured {} frames from DWM (first after {:.3} s)", self.captured, self.first_capture.unwrap_or(-1.0));
        println!("encoded {} frames ({fps:.1} fps), {} keyframes, {mbps:.2} Mbit/s", self.frames, self.keyframes);
        for (name, v) in [
            ("convert (BGRA→NV12)", &mut self.convert_us),
            ("encode incl. convert", &mut self.encode_us),
            ("DWM present → bitstream", &mut self.capture_to_bitstream_us),
        ] {
            println!(
                "  {name:<26} p50 {:>6} us  p95 {:>6} us  p99 {:>6} us  max {:>6} us",
                pct(v, 0.5), pct(v, 0.95), pct(v, 0.99), pct(v, 1.0)
            );
        }
    }
}

pub fn run(opts: &Options) -> Result<()> {
    if let Some(dir) = opts.out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tb = Testbed::start(opts.mode, &opts.app)?;
    let freq = tb.capture.qpc_freq();
    let mut encoder = veylith_encoder::open(
        tb.capture.device(),
        EncoderConfig {
            codec: opts.codec,
            width: opts.mode.width,
            height: opts.mode.height,
            fps: opts.mode.refresh_hz,
            bitrate_bps: (opts.bitrate_mbps * 1e6) as u64,
            idr_interval_frames: opts.mode.refresh_hz * 10,
        },
        veylith_encoder::Backend::from_env(),
    )?;
    println!("encoder: {}", encoder.name());
    let mut file = std::io::BufWriter::new(std::fs::File::create(&opts.out)?);
    let mut pacer = FramePacer::new(opts.mode.refresh_hz);
    let mut stats = Stats::default();
    let mut last_present_qpc = 0i64;

    let start = Instant::now();
    let end = start + Duration::from_secs_f64(opts.seconds);
    let mut switch = opts.bitrate_at;
    let (mut sec_bytes, mut sec_idx) = (0u64, 0u64);
    while Instant::now() < end && !platform::stop_requested() {
        if let Some((at, mbps)) = switch.filter(|(at, _)| start.elapsed().as_secs_f64() >= *at) {
            let t = Instant::now();
            encoder.set_bitrate((mbps * 1e6) as u64)?;
            println!("t={at:.1}s set_bitrate({mbps} Mbit/s) took {} us", t.elapsed().as_micros());
            switch = None;
        }
        let s = start.elapsed().as_secs();
        if opts.bitrate_at.is_some() && s > sec_idx {
            println!("  second {sec_idx}: {:.2} Mbit/s", sec_bytes as f64 * 8.0 / 1e6);
            sec_bytes = 0;
            sec_idx = s;
        }
        let now = Instant::now();
        tb.maintain();
        let timeout = pacer.wait_timeout(now, Duration::from_millis(100));
        let decision = match tb.capture.next_frame(timeout.as_micros().div_ceil(1000) as u32)? {
            Some(f) => {
                last_present_qpc = f.present_qpc;
                stats.captured += 1;
                stats.first_capture.get_or_insert(start.elapsed().as_secs_f64());
                pacer.on_frame(Instant::now())
            }
            None => pacer.on_idle(Instant::now()),
        };
        tracing::trace!(t_ms = start.elapsed().as_secs_f64() * 1e3, timeout_ms = timeout.as_secs_f64() * 1e3, ?decision, "pace");
        if decision != Decision::EncodeNow {
            continue;
        }
        let Some(tex) = tb.capture.frame_texture().cloned() else { continue };
        pacer.mark_encoded(Instant::now());
        let pts = (last_present_qpc as i128 * 10_000_000 / freq as i128) as i64;
        let ef = encoder.encode(&tex, pts, false)?;
        let done = veylith_capture::qpc_now();

        stats.frames += 1;
        stats.bytes += ef.data.len() as u64;
        sec_bytes += ef.data.len() as u64;
        stats.keyframes += ef.keyframe as u64;
        stats.encode_us.push(ef.encode_time.as_micros() as u64);
        stats.convert_us.push(ef.convert_time.as_micros() as u64);
        stats.capture_to_bitstream_us.push(((done - last_present_qpc) as i128 * 1_000_000 / freq as i128) as u64);
        file.write_all(&ef.data)?;
    }
    let secs = start.elapsed().as_secs_f64();
    file.flush()?;
    drop(encoder);
    tb.finish()?;

    info!(out = %opts.out.display(), codec = ?opts.codec, "elementary stream written");
    stats.print(secs);
    Ok(())
}
