//! `veylith-host audio-test --pid PID [--seconds N] [--out FILE.wav] [--session-volume 0..1] [--mute]`: captures the
//! audio of a process tree with WASAPI process loopback (veylith-audio), runs every
//! 5 ms packet through the AUDIO protocol encode → decode path and writes the
//! decoded PCM to a WAV file. Prints packet/interval/silence statistics.

use std::path::PathBuf;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use veylith_audio::{CHANNELS, PACKET_FRAMES, PACKET_US, SAMPLE_RATE};
use veylith_protocol::{self as proto, AUDIO_CODEC_PCM_S16LE, MAX_DATAGRAM, Message};

pub struct Options {
    pub pid: u32,
    pub seconds: f64,
    pub out: PathBuf,
    /// Mute the process's PC audio sessions for the second half of the run
    /// (checks that process loopback still captures muted sessions).
    pub mute_half: bool,
    /// Set the process's PC session volume (mixer slider, 0.0–1.0) for the whole run, restored after;
    /// with `mute` also muted (checks which volume stages reach the loopback tap).
    pub session_volume: Option<f32>,
    pub mute: bool,
    /// Leave the session volume/mute as set (Windows remembers it per app) instead of restoring it.
    pub leave: bool,
    /// Clear the sessions' mute flag first (left as is afterwards).
    pub unmute: bool,
    /// Set the PC output (endpoint) volume for the run, restored after.
    pub endpoint_volume: Option<f32>,
    /// Mute the PC output device for the run, restored after.
    pub endpoint_mute: bool,
}

struct Sent {
    datagram: Vec<u8>,
    silence_filled: bool,
    emitted_us: u64,
}

fn wav_bytes(samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let block_align = (CHANNELS * 2) as u16;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes()); // PCM
    b.extend_from_slice(&(CHANNELS as u16).to_le_bytes());
    b.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    b.extend_from_slice(&(SAMPLE_RATE * block_align as u32).to_le_bytes());
    b.extend_from_slice(&block_align.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        b.extend_from_slice(&s.to_le_bytes());
    }
    b
}

fn dbfs(x: f64) -> f64 {
    if x <= 0.0 { f64::NEG_INFINITY } else { 20.0 * (x / 32768.0).log10() }
}

fn summary(name: &str, v: &mut [u64]) {
    if v.is_empty() {
        println!("{name}: no samples");
        return;
    }
    v.sort_unstable();
    let avg = v.iter().sum::<u64>() as f64 / v.len() as f64;
    let pct = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    println!(
        "{name}: n={} min={} avg={avg:.0} p50={} p99={} max={} µs",
        v.len(),
        v[0],
        pct(0.5),
        pct(0.99),
        v[v.len() - 1]
    );
}

pub fn run(opts: &Options) -> Result<()> {
    let _muter = opts.mute_half.then(|| {
        let (pid, secs) = (opts.pid, opts.seconds);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs_f64(secs / 2.0));
            let mut m = veylith_audio::session_mute::SessionMute::new();
            let tree = crate::platform::process_tree(pid);
            println!("muting PC sessions of {tree:?}: {} muted", m.mute_pids(&tree));
            std::thread::sleep(Duration::from_secs_f64(secs / 2.0 + 0.5));
            m.restore();
            println!("PC mute restored");
        })
    });
    let _volume = (opts.session_volume.is_some() || opts.mute).then(|| {
        let mut m = veylith_audio::session_mute::SessionMute::with(opts.mute, opts.session_volume);
        let tree = crate::platform::process_tree(opts.pid);
        println!("session volume {:?}, mute {} for {tree:?}: {} sessions", opts.session_volume, opts.mute, m.mute_pids(&tree));
        m
    });
    if let Ok((scalar, db, muted)) = veylith_audio::session_mute::endpoint_volume() {
        println!("PC output volume: {:.0} % ({db:.1} dB), muted {muted}", scalar * 100.0);
    }
    let endpoint_prev = opts.endpoint_volume.and_then(|v| veylith_audio::session_mute::set_endpoint_volume(v).ok());
    struct RestoreEndpoint(Option<f32>);
    impl Drop for RestoreEndpoint {
        fn drop(&mut self) {
            if let Some(v) = self.0 {
                let _ = veylith_audio::session_mute::set_endpoint_volume(v);
                println!("PC output volume restored to {:.0} %", v * 100.0);
            }
        }
    }
    let _restore_endpoint = RestoreEndpoint(endpoint_prev);
    struct RestoreMute(Option<bool>);
    impl Drop for RestoreMute {
        fn drop(&mut self) {
            if let Some(m) = self.0 {
                let _ = veylith_audio::session_mute::set_endpoint_mute(m);
                println!("PC output mute restored to {m}");
            }
        }
    }
    let _restore_mute = RestoreMute(opts.endpoint_mute.then(|| veylith_audio::session_mute::set_endpoint_mute(true).ok()).flatten());
    if opts.endpoint_mute {
        println!("PC output muted for the run");
    }
    if let Some(v) = opts.endpoint_volume {
        println!("PC output volume set to {:.0} % for the run", v * 100.0);
    }
    if opts.unmute {
        let tree = crate::platform::process_tree(opts.pid);
        println!("unmuted {} sessions of {tree:?}", veylith_audio::session_mute::SessionMute::set_mute_pids(&tree, false));
    }
    let _volume = if opts.leave {
        std::mem::forget(_volume);
        None
    } else {
        _volume
    };
    if let Some(dir) = opts.out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let (tx, rx) = channel::<Sent>();
    let capture = veylith_audio::start_packetized(opts.pid, move |p| {
        let mut payload = Vec::with_capacity(p.samples.len() * 2);
        proto::pcm_s16le_bytes(p.samples, &mut payload);
        let mut datagram = Vec::with_capacity(proto::AUDIO_HEADER_LEN + payload.len());
        proto::encode(
            &Message::Audio {
                seq: p.seq,
                timestamp_us: p.timestamp_us,
                codec: AUDIO_CODEC_PCM_S16LE,
                channels: CHANNELS as u8,
                sample_rate_div100: (SAMPLE_RATE / 100) as u16,
                frames: (p.samples.len() / CHANNELS) as u16,
                payload: &payload,
            },
            &mut datagram,
        );
        let _ = tx.send(Sent { datagram, silence_filled: p.silence_filled, emitted_us: veylith_audio::host_time_us() });
    })
    .with_context(|| format!("start process-loopback capture of pid {}", opts.pid))?;
    println!("capturing process tree of pid {} for {} s …", opts.pid, opts.seconds);

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_secs_f64(opts.seconds);
    let mut pcm: Vec<i16> = Vec::new();
    let (mut packets, mut silence_filled, mut bad, mut seq_gaps, mut max_datagram) = (0u64, 0u64, 0u64, 0u64, 0usize);
    let (mut last_seq, mut last_ts, mut last_emit): (Option<u32>, Option<u64>, Option<u64>) = (None, None, None);
    let (mut ts_deltas, mut emit_intervals) = (Vec::new(), Vec::new());
    let (mut ts_not_5ms, mut peak, mut sq_sum, mut audible_samples) = (0u64, 0i32, 0f64, 0u64);
    let mut first_ts = None;

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if !capture.is_running() {
            break;
        }
        let s = match rx.recv_timeout((deadline - now).min(Duration::from_millis(100))) {
            Ok(s) => s,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        packets += 1;
        silence_filled += s.silence_filled as u64;
        max_datagram = max_datagram.max(s.datagram.len());
        let Ok(Message::Audio { seq, timestamp_us, codec, channels, sample_rate_div100, frames, payload }) =
            proto::decode(&s.datagram)
        else {
            bad += 1;
            continue;
        };
        if codec != AUDIO_CODEC_PCM_S16LE
            || channels as usize != CHANNELS
            || sample_rate_div100 as u32 * 100 != SAMPLE_RATE
            || frames as usize != PACKET_FRAMES
            || s.datagram.len() > MAX_DATAGRAM
        {
            bad += 1;
        }
        if let Some(l) = last_seq
            && seq != l.wrapping_add(1)
        {
            seq_gaps += 1;
        }
        last_seq = Some(seq);
        if let Some(l) = last_ts {
            let d = timestamp_us.wrapping_sub(l);
            ts_not_5ms += (d != PACKET_US) as u64;
            ts_deltas.push(d);
        }
        first_ts.get_or_insert(timestamp_us);
        last_ts = Some(timestamp_us);
        if let Some(l) = last_emit {
            emit_intervals.push(s.emitted_us.saturating_sub(l));
        }
        last_emit = Some(s.emitted_us);
        for v in proto::pcm_s16le_samples(payload) {
            peak = peak.max((v as i32).abs());
            sq_sum += v as f64 * v as f64;
            audible_samples += (v != 0) as u64;
            pcm.push(v);
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let running = capture.is_running();
    let cstats = capture.stats();
    let stop_result = capture.stop();

    std::fs::write(&opts.out, wav_bytes(&pcm)).with_context(|| format!("write {}", opts.out.display()))?;
    let rms = if pcm.is_empty() { 0.0 } else { (sq_sum / pcm.len() as f64).sqrt() };
    let span_s = match (first_ts, last_ts) {
        (Some(a), Some(b)) => (b - a + PACKET_US) as f64 / 1e6,
        _ => 0.0,
    };
    println!("--- audio-test pid {} ({elapsed:.2} s wall) ---", opts.pid);
    println!(
        "WASAPI: buffers={} frames={} ({:.2} s) silent_flag_buffers={} discontinuities={} timestamp_errors={} max_buffer_frames={}",
        cstats.buffers,
        cstats.frames,
        cstats.frames as f64 / SAMPLE_RATE as f64,
        cstats.silent_buffers,
        cstats.discontinuities,
        cstats.timestamp_errors,
        cstats.max_buffer_frames
    );
    println!(
        "packets={packets} (expected ≈{:.0} for the wall time) silence_filled={silence_filled} captured={} timestamp span={span_s:.3} s",
        elapsed * 1e6 / PACKET_US as f64,
        packets - silence_filled
    );
    println!(
        "protocol roundtrip: bad={bad} seq_gaps={seq_gaps} max_datagram={max_datagram} B (limit {MAX_DATAGRAM}) timestamp deltas != 5000 µs: {ts_not_5ms}"
    );
    summary("packet timestamp delta", &mut ts_deltas);
    summary("packet emission interval", &mut emit_intervals);
    println!(
        "level: peak {:.1} dBFS, rms {:.1} dBFS, non-zero samples {audible_samples}/{}",
        dbfs(peak as f64),
        dbfs(rms),
        pcm.len()
    );
    println!("wrote {} ({:.2} s of audio)", opts.out.display(), pcm.len() as f64 / (SAMPLE_RATE as f64 * CHANNELS as f64));
    if !running {
        println!("capture thread ended before the deadline");
    }
    stop_result.context("audio capture thread failed")?;
    if bad > 0 || seq_gaps > 0 {
        bail!("{bad} malformed packets, {seq_gaps} sequence gaps");
    }
    Ok(())
}
