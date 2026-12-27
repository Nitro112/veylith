//! Phase 1 validation: virtual display → test app → capture → cleanup.
//!
//! Every check is measured, not assumed, and reported as PASS/FAIL.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use veylith_capture::DisplayCapture;
use veylith_display::parsec::ParsecVdd;
use veylith_display::{DisplayManager, DisplayMode, VirtualDisplayBackend, gdi, topology};
use tracing::{info, warn};

use crate::platform;

pub struct Options {
    pub mode: DisplayMode,
    pub seconds: f64,
    pub out_dir: PathBuf,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: DisplayMode { width: 1920, height: 1080, refresh_hz: 60 },
            seconds: 5.0,
            out_dir: PathBuf::from("run"),
        }
    }
}

struct Report(Vec<(String, bool, String)>);

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        if ok {
            info!(check = name, %detail, "PASS");
        } else {
            warn!(check = name, %detail, "FAIL");
        }
        self.0.push((name.to_owned(), ok, detail));
    }
    fn print(&self) -> bool {
        println!("\n=== Phase 1 report ===");
        for (name, ok, detail) in &self.0 {
            println!("[{}] {name}: {detail}", if *ok { "PASS" } else { "FAIL" });
        }
        let all = self.0.iter().all(|c| c.1);
        println!("=== {} ===", if all { "ALL CHECKS PASSED" } else { "SOME CHECKS FAILED" });
        all
    }
}

/// Kills the test app on every exit path.
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn test_pattern_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let p = exe.with_file_name("test-pattern.exe");
    anyhow::ensure!(p.exists(), "{} not found; build it with `cargo build -p veylith-test-pattern`", p.display());
    Ok(p)
}

pub fn run(opts: &Options) -> Result<bool> {
    std::fs::create_dir_all(&opts.out_dir)?;
    let _lock = platform::SessionLock::acquire()?;
    let mut report = Report(Vec::new());

    let backend = Arc::new(ParsecVdd::open().context("opening Parsec Virtual Display Driver")?);
    let manager = DisplayManager::new(
        Arc::clone(&backend) as Arc<dyn VirtualDisplayBackend>,
        platform::recovery_path(),
    );
    manager.recover_if_needed()?;

    let layout_before = topology::current_layout();
    info!(?layout_before, "desktop layout before session");

    // 1. Create the virtual display.
    let t0 = Instant::now();
    let vd = manager.create(opts.mode)?;
    let create_ms = t0.elapsed().as_millis();
    let vrect = vd.rect();
    report.check(
        "virtual display created",
        gdi::current_mode(vd.gdi_name()) == Some(opts.mode),
        format!("{} at {:?}, mode {:?}, {create_ms} ms", vd.gdi_name(), vrect, gdi::current_mode(vd.gdi_name())),
    );
    let others: Vec<_> = gdi::attached().into_iter().filter(|d| d.gdi_name != vd.gdi_name()).collect();
    let layout_unchanged = others.iter().all(|d| {
        layout_before.iter().any(|b| b.gdi_name == d.gdi_name && b.rect == d.rect && b.primary == d.primary)
    }) && others.len() == layout_before.len();
    report.check(
        "existing displays untouched",
        layout_unchanged,
        format!("{} other displays keep position and primary flag", others.len()),
    );

    // 2. Launch the test application on it.
    let child = Command::new(test_pattern_exe()?)
        .args(["--rect", &format!("{},{},{},{}", vrect.left, vrect.top, vrect.width(), vrect.height())])
        .stdout(Stdio::null())
        .spawn()
        .context("launching test pattern")?;
    let pid = child.id();
    let job = platform::KillOnCloseJob::new()?;
    job.assign(&child)?;
    let mut child = ChildGuard(child);

    let start = Instant::now();
    let window = loop {
        if let Some(w) = platform::process_windows(pid).into_iter().next() {
            break Some(w);
        }
        if start.elapsed() > Duration::from_secs(5) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    match &window {
        Some(w) => {
            let on_virtual = w.monitor.as_deref() == Some(vd.gdi_name()) && vrect.contains(&w.rect);
            report.check(
                "test app window on virtual display",
                on_virtual,
                format!("window {:?} on monitor {:?}", w.rect, w.monitor),
            );
            let overlaps: Vec<_> = others
                .iter()
                .filter(|d| d.rect.is_some_and(|r| r.intersects(&w.rect)))
                .map(|d| d.gdi_name.clone())
                .collect();
            report.check(
                "test app not on any other display",
                overlaps.is_empty(),
                if overlaps.is_empty() { "no overlap with other displays".to_string() } else { format!("overlaps {overlaps:?}") },
            );
        }
        None => report.check("test app window on virtual display", false, "no window within 5 s"),
    }

    // 3. Capture the virtual display.
    let mut capture = DisplayCapture::open(vd.gdi_name())?;
    let freq = capture.qpc_freq();
    let (cw, ch) = capture.size();
    report.check(
        "capture opened on virtual display",
        (cw, ch) == (opts.mode.width, opts.mode.height),
        format!("{}x{} via adapter {}", cw, ch, capture.adapter_name()),
    );

    let mut latencies_us = Vec::new();
    let mut accumulated_extra = 0u64;
    let mut first_counter = None;
    let mut last_counter = None;
    let mut first_present = None;
    let mut last_present = 0i64;
    let deadline = Instant::now() + Duration::from_secs_f64(opts.seconds);
    while Instant::now() < deadline && !platform::stop_requested() {
        let Some(f) = capture.next_frame(100)? else { continue };
        latencies_us.push(f.capture_latency(freq).as_micros() as u64);
        accumulated_extra += f.accumulated_frames.saturating_sub(1) as u64;
        first_present.get_or_insert(f.present_qpc);
        last_present = f.present_qpc;
        if f.sequence == 1 {
            first_counter = dump_and_decode(&capture, &opts.out_dir.join("phase1_first.bmp"))?;
        }
    }
    if !latencies_us.is_empty() {
        last_counter = dump_and_decode(&capture, &opts.out_dir.join("phase1_last.bmp"))?;
    }

    let n = latencies_us.len();
    let span_s = first_present.map(|f| (last_present - f) as f64 / freq as f64).unwrap_or(0.0);
    let fps = if span_s > 0.0 { (n.saturating_sub(1)) as f64 / span_s } else { 0.0 };
    latencies_us.sort_unstable();
    let pct = |p: f64| latencies_us.get(((n as f64 - 1.0) * p) as usize).copied().unwrap_or(0);
    report.check(
        "frames captured at target rate",
        fps >= opts.mode.refresh_hz as f64 * 0.9,
        format!("{n} frames, {fps:.1} fps over {span_s:.2} s, {accumulated_extra} frames coalesced by DWM"),
    );
    println!(
        "capture latency (DWM present → acquire): p50 {} us, p95 {} us, p99 {} us, max {} us",
        pct(0.5), pct(0.95), pct(0.99), pct(1.0)
    );
    match (first_counter, last_counter) {
        (Some(a), Some(b)) => report.check(
            "captured content is the test app",
            b > a,
            format!("decoded test-pattern frame counter advanced {a} → {b}"),
        ),
        _ => report.check("captured content is the test app", false, "frame counter not decodable"),
    }

    // 4. Teardown.
    drop(capture);
    let _ = child.0.kill();
    let _ = child.0.wait();
    drop(child);
    let gdi_name = vd.gdi_name().to_owned();
    vd.release()?;
    report.check(
        "virtual display removed",
        gdi::display_rect(&gdi_name).is_none(),
        format!("{gdi_name} no longer attached"),
    );
    report.check(
        "desktop layout restored",
        topology::current_layout() == layout_before,
        "layout equals pre-session layout",
    );
    report.check(
        "recovery record cleared",
        !manager.recovery_path().exists(),
        manager.recovery_path().display().to_string(),
    );
    drop(manager);
    drop(backend);

    Ok(report.print())
}

/// Saves the current frame as BMP and decodes the test pattern's counter.
fn dump_and_decode(capture: &DisplayCapture, path: &Path) -> Result<Option<u32>> {
    let Some((px, w, h)) = capture.read_frame_bgra()? else { return Ok(None) };
    write_bmp(path, &px, w, h)?;
    let mut v = 0u32;
    for i in 0..32u32 {
        let x = 16 + 32 * i + 12;
        let y = 28u32;
        if x >= w || y >= h {
            return Ok(None);
        }
        let o = ((y * w + x) * 4) as usize;
        let lum = (px[o] as u32 + px[o + 1] as u32 + px[o + 2] as u32) / 3;
        // Blocks are pure black or white; anything else means the pattern isn't there.
        if (40..215).contains(&lum) {
            return Ok(None);
        }
        v = (v << 1) | (lum >= 215) as u32;
    }
    info!(path = %path.display(), counter = v, "frame saved");
    Ok(Some(v))
}

fn write_bmp(path: &Path, bgra: &[u8], w: u32, h: u32) -> Result<()> {
    let data_len = (w * h * 4) as usize;
    let mut out = Vec::with_capacity(54 + data_len);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 4]); // BI_RGB
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    out.extend_from_slice(&[0; 16]);
    out.extend_from_slice(bgra);
    std::fs::write(path, out)?;
    Ok(())
}
