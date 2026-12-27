//! A running stream: sealed UDP media from the host (PROTOCOL.md v1 §4) → frame reassembly →
//! hardware decode and present ([`video`]), PCM audio ([`audio`]), and input back to the host
//! ([`input`]). Threads: `media-rx` (socket), `video` (decode + present), `audio` (WASAPI),
//! `input` (keyboard/mouse/controllers). Dropping the [`Stream`] stops them.

mod audio;
mod input;
mod video;

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use veylith_protocol::{self as proto, Message, Reassembler};
use veylith_session_security::media::SessionKey;
use veylith_session_security::media_link::{MediaLink, RecvStats, Role};

use crate::control::StreamInfo;

/// Codecs this PC can decode in hardware (HELLO). H.264 always (Microsoft's decoder ships with
/// Windows); HEVC when a decoder for it is registered.
pub fn supported_codecs() -> Vec<String> {
    let mut c = vec!["h264".to_string()];
    if video::hevc_decoder_available() {
        c.push("hevc".into());
    }
    c
}

pub const INTEL: u32 = 0x8086;

/// HELLO codecs for the Settings → Video codec choice. "auto": HEVC when this PC decodes it, except
/// on Intel graphics (integrated GPUs, often in slower laptops: H.264 is lighter to decode; the user's
/// laptop stuttered with HEVC and ran smoothly with H.264) or after a session showed HEVC too slow here.
pub fn hello_codecs(s: &crate::store::Settings) -> Vec<String> {
    let all = supported_codecs();
    let h264 = vec!["h264".to_string()];
    match s.codec.as_str() {
        "h264" => h264,
        "hevc" => all,
        _ if s.auto_h264 || video::gpu_vendor() == Some(INTEL) => h264,
        _ => all,
    }
}

/// Why "auto" means H.264 here (for the Settings screen), if it does.
pub fn auto_reason(s: &crate::store::Settings) -> Option<&'static str> {
    if !supported_codecs().iter().any(|c| c == "hevc") {
        Some("this PC has no HEVC decoder")
    } else if s.auto_h264 {
        Some("HEVC could not keep up on this PC")
    } else if video::gpu_vendor() == Some(INTEL) {
        Some("Intel graphics decode H.264 more easily")
    } else {
        None
    }
}

/// State shared by the stream threads.
pub(crate) struct Shared {
    pub running: AtomicBool,
    pub link: MediaLink,
    pub host: SocketAddr,
    pub audio: audio::Ring,
    /// The decoder lost its reference (error): the receive thread asks the host for a keyframe.
    pub need_idr: AtomicBool,
    pub window_size: Mutex<Option<(u32, u32)>>,
    pub frames_shown: AtomicU64,
    pub decode_us_last: AtomicU32,
    /// Decode time since the last CLIENT_STATS: sum, count, max (µs).
    pub decode_us_sum: AtomicU64,
    pub decode_n: AtomicU64,
    pub decode_us_max: AtomicU32,
    /// RUMBLE per pad: (large, small, when received).
    pub rumble: Mutex<[(u8, u8, Option<Instant>); 4]>,
}

impl Shared {
    pub fn send(&self, msg: &Message<'_>) {
        let mut out = Vec::with_capacity(64);
        proto::encode(msg, &mut out);
        let _ = self.link.send_to(&out, self.host);
    }
}

pub struct Stream {
    shared: Arc<Shared>,
    input: input::Input,
    threads: Vec<JoinHandle<()>>,
}

impl Stream {
    /// Starts receiving and presenting into `hwnd` (client area `size`). `ended` is called once if
    /// the stream stops on its own (host gone, decoder failure).
    /// `learn`: the session runs HEVC chosen by "auto"; if decoding falls behind, remember H.264 for
    /// the next session and tell the user through `notice`.
    pub fn start(
        info: &StreamInfo,
        hwnd: isize,
        size: (u32, u32),
        play_audio: bool,
        learn: bool,
        ended: impl Fn(String) + Send + Sync + 'static,
        notice: impl Fn(&'static str, String) + Send + Sync + 'static,
    ) -> Result<Self> {
        let notice: Arc<dyn Fn(&'static str, String) + Send + Sync> = Arc::new(notice);
        let key = SessionKey::from_b64(&info.key_b64).context("bad session key")?;
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.set_read_timeout(Some(Duration::from_millis(20)))?;
        // Large receive buffer: a 4K keyframe is hundreds of datagrams in one burst.
        let link = MediaLink::sealed(socket, &key, info.session_id, Role::Client);
        let shared = Arc::new(Shared {
            running: AtomicBool::new(true),
            link,
            host: info.host,
            audio: audio::Ring::default(),
            need_idr: AtomicBool::new(false),
            window_size: Mutex::new(None),
            frames_shown: AtomicU64::new(0),
            decode_us_last: AtomicU32::new(0),
            decode_us_sum: AtomicU64::new(0),
            decode_n: AtomicU64::new(0),
            decode_us_max: AtomicU32::new(0),
            rumble: Mutex::new([(0, 0, None); 4]),
        });
        let ended: Arc<dyn Fn(String) + Send + Sync> = Arc::new(ended);
        let (tx, rx) = sync_channel::<proto::Frame>(16);
        let mut threads = Vec::new();

        // The decoder and swap chain are created on the video thread (COM multithreaded apartment;
        // the UI thread is single-threaded for WebView2); start() waits for the result.
        {
            let (vshared, vended) = (Arc::clone(&shared), Arc::clone(&ended));
            let (codec, ssize, fps) = (info.codec.clone(), (info.width, info.height), info.fps);
            let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<()>>();
            threads.push(std::thread::Builder::new().name("video".into()).spawn(move || {
                match video::Video::new(hwnd, size, &codec, ssize, fps) {
                    Ok(v) => {
                        let _ = init_tx.send(Ok(()));
                        video_loop(v, rx, vshared, vended);
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                    }
                }
            })?);
            if let Err(e) = init_rx.recv().unwrap_or_else(|_| Err(anyhow::anyhow!("video thread died"))) {
                shared.running.store(false, Ordering::Release);
                for t in threads.drain(..) {
                    let _ = t.join();
                }
                return Err(e);
            }
        }
        {
            let (shared, ended) = (Arc::clone(&shared), Arc::clone(&ended));
            let notice = Arc::clone(&notice);
            threads.push(std::thread::Builder::new().name("media-rx".into()).spawn(move || recv_loop(shared, tx, ended, learn, notice))?);
        }
        if play_audio {
            let shared = Arc::clone(&shared);
            threads.push(std::thread::Builder::new().name("audio".into()).spawn(move || {
                if let Err(e) = audio::play(&shared) {
                    tracing::warn!("audio playback stopped: {e:#}");
                }
            })?);
        }
        let input = input::Input::start(Arc::clone(&shared));
        tracing::info!(codec = %info.codec, w = info.width, h = info.height, fps = info.fps, host = %info.host, "stream started");
        Ok(Self { shared, input, threads })
    }

    pub fn resize(&self, w: u32, h: u32) {
        if w > 0 && h > 0 {
            *self.shared.window_size.lock().unwrap() = Some((w, h));
        }
    }

    pub fn key(&self, code: u16, down: bool) {
        self.input.key(code, down);
    }

    pub fn mouse_move(&self, dx: i32, dy: i32) {
        self.input.mouse(dx, dy, None, 0, 0);
    }

    pub fn mouse_button(&self, bit: u8, down: bool) {
        self.input.mouse(0, 0, Some((bit, down)), 0, 0);
    }

    pub fn wheel(&self, wheel: i32, hwheel: i32) {
        self.input.mouse(0, 0, None, wheel, hwheel);
    }

    /// Focus lost: release every key and button on the host.
    pub fn release_all(&self) {
        self.input.release_all();
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.input.stop();
        self.shared.running.store(false, Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        tracing::info!(frames = self.shared.frames_shown.load(Ordering::Relaxed), "stream stopped");
    }
}

fn recv_loop(
    shared: Arc<Shared>,
    tx: SyncSender<proto::Frame>,
    ended: Arc<dyn Fn(String) + Send + Sync>,
    mut learn: bool,
    notice: Arc<dyn Fn(&'static str, String) + Send + Sync>,
) {
    // Client side of the stats line (since the previous HOST_STATS).
    let (mut st_shown, mut st_at) = (0u64, Instant::now());
    // "auto" + HEVC: two 5 s windows in a row with < 90 % of received frames shown = too slow here.
    let (mut prev_frames, mut prev_shown, mut slow_windows) = (0u64, 0u64, 0u32);
    let epoch = Instant::now();
    let mut r = Reassembler::new();
    let mut stats = RecvStats::default();
    let mut buf = vec![0u8; 2048];
    let mut last_hello = Instant::now() - Duration::from_secs(10);
    let mut last_idr = Instant::now() - Duration::from_secs(10);
    let mut last_rx = Instant::now();
    let mut last_log = Instant::now();
    let (mut frames, mut dropped_full, mut rtt_us) = (0u64, 0u64, 0u64);
    // CLIENT_STATS every 2 s (sent by the control thread if the host asks for it).
    let (mut cs_at, mut cs_frames, mut cs_shown, mut cs_bytes, mut cs_lost, mut cs_idr) = (Instant::now(), 0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut video_bytes, mut idr_sent) = (0u64, 0u64);
    // Opus audio (PROTOCOL.md AUDIO codec 1) is decoded here and queued as PCM.
    let (mut opus, mut opus_pcm, mut opus_buf): (Option<veylith_audio::opus::Decoder>, Vec<i16>, Vec<u8>) = (None, Vec::new(), Vec::new());
    while shared.running.load(Ordering::Acquire) {
        if last_hello.elapsed() >= Duration::from_secs(1) {
            // Keeps the host's view of this client alive and measures RTT.
            shared.send(&Message::Hello { max_width: 3840, max_height: 2160, max_fps: 240, codecs: 1 });
            shared.send(&Message::Ping { client_time_us: epoch.elapsed().as_micros() as u64 });
            last_hello = Instant::now();
        }
        let want_idr = r.waiting_for_idr() || shared.need_idr.load(Ordering::Acquire);
        if want_idr && last_idr.elapsed() >= Duration::from_millis(100) {
            shared.send(&Message::IdrRequest { last_good_frame_id: r.last_good_frame() });
            shared.need_idr.store(false, Ordering::Release);
            last_idr = Instant::now();
            idr_sent += 1;
        }
        if cs_at.elapsed() >= Duration::from_secs(2) {
            let dt = cs_at.elapsed().as_secs_f64();
            let shown = shared.frames_shown.load(Ordering::Relaxed);
            let lost = r.stats.frames_dropped + dropped_full;
            let n = shared.decode_n.swap(0, Ordering::Relaxed);
            let sum = shared.decode_us_sum.swap(0, Ordering::Relaxed);
            let max = shared.decode_us_max.swap(0, Ordering::Relaxed);
            let st = veylith_session_security::framing::ClientStats {
                received_fps_x10: ((frames - cs_frames) as f64 / dt * 10.0).round() as u32,
                shown_fps_x10: ((shown - cs_shown) as f64 / dt * 10.0).round() as u32,
                received_kbps: ((video_bytes - cs_bytes) as f64 * 8.0 / dt / 1000.0).round() as u32,
                lost_frames: (lost - cs_lost) as u32,
                idr_requests: (idr_sent - cs_idr) as u32,
                decode_avg_us: (n > 0).then(|| (sum / n) as u32),
                decode_max_us: (n > 0).then_some(max),
                client_delay_avg_us: None,
                rtt_us: (rtt_us > 0).then_some(rtt_us as u32),
                audio_buffer_us: Some(shared.audio.buffered_us()),
                audio_underruns: None,
                decoder: Some("D3D11 video".into()),
                output: Some("d3d11".into()), // decode time here = the decode call (GPU work runs on asynchronously)
            };
            (cs_at, cs_frames, cs_shown, cs_bytes, cs_lost, cs_idr) = (Instant::now(), frames, shown, video_bytes, lost, idr_sent);
            if let Ok(j) = serde_json::to_string(&st) {
                notice("client_stats", j);
            }
        }
        if last_rx.elapsed() > Duration::from_secs(6) {
            ended("The connection to the PC was lost.".into());
            return;
        }
        if last_log.elapsed() >= Duration::from_secs(5) {
            tracing::info!(
                frames,
                shown = shared.frames_shown.load(Ordering::Relaxed),
                dropped_full,
                rtt_us,
                decode_us = shared.decode_us_last.load(Ordering::Relaxed),
                reassembly = ?r.stats,
                "stream stats"
            );
            last_log = Instant::now();
            let shown = shared.frames_shown.load(Ordering::Relaxed);
            let (df, ds) = (frames - prev_frames, shown - prev_shown);
            (prev_frames, prev_shown) = (frames, shown);
            if learn && df >= 100 {
                slow_windows = if ds * 10 < df * 9 { slow_windows + 1 } else { 0 };
                if slow_windows >= 2 {
                    learn = false;
                    let dir = crate::store::data_dir();
                    let mut s = crate::store::Settings::load(&dir);
                    s.auto_h264 = true;
                    let _ = s.save(&dir);
                    tracing::warn!(received = df, shown = ds, "HEVC decoding falls behind; Automatic will use H.264 from now on");
                    notice("notice", "This PC can't keep up with HEVC. Veylith uses H.264 from the next game (Settings → Video codec).".into());
                }
            }
        }
        let Ok(Some((datagram, _))) = shared.link.recv(&mut buf, &mut stats) else { continue };
        last_rx = Instant::now();
        let decoded = proto::decode(datagram);
        let frame = match &decoded {
            Ok(Message::Video(f)) => {
                video_bytes += f.payload.len() as u64;
                r.push(f)
            }
            Ok(Message::VideoFec(f)) => {
                video_bytes += f.payload.len() as u64;
                r.push_fec(f)
            }
            _ => None,
        };
        match decoded {
            Ok(Message::Video(_) | Message::VideoFec(_)) => {
                if let Some(frame) = frame {
                    frames += 1;
                    match tx.try_send(frame) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            // Decoder far behind: skip ahead from the next keyframe.
                            dropped_full += 1;
                            shared.need_idr.store(true, Ordering::Release);
                        }
                        Err(TrySendError::Disconnected(_)) => return,
                    }
                }
            }
            Ok(Message::Audio { payload, codec, frames, .. }) => {
                if codec == proto::AUDIO_CODEC_OPUS {
                    if opus.is_none() {
                        opus = veylith_audio::opus::Decoder::new(48_000, 2).map_err(|e| tracing::warn!("Opus decoder: {e}")).ok();
                    }
                    if let Some(d) = opus.as_mut() {
                        if d.decode(Some(payload), frames as usize, &mut opus_pcm).is_ok() {
                            proto::pcm_s16le_bytes(&opus_pcm, &mut opus_buf);
                            shared.audio.push(&opus_buf);
                        }
                    }
                } else {
                    shared.audio.push(payload);
                }
            }
            Ok(Message::Rumble { pad, large, small, .. }) => {
                // Applied by the input thread (XInputSetState), which also times it out.
                if let Some(r) = shared.rumble.lock().unwrap().get_mut(pad as usize) {
                    *r = (large, small, Some(Instant::now()));
                }
            }
            Ok(Message::HostStats(h)) => {
                let s = st_at.elapsed().as_secs_f64().max(0.001);
                let shown = shared.frames_shown.load(Ordering::Relaxed);
                let line = format!(
                    "Game {:.0} fps · stream {:.0} fps · shown here {:.0} fps · {:.1} / {} Mbit/s{} · network {:.1} ms · encode {:.1} ms · decode {:.1} ms",
                    h.game_fps_x10 as f64 / 10.0,
                    h.stream_fps_x10 as f64 / 10.0,
                    (shown - st_shown) as f64 / s,
                    h.bitrate_kbps as f64 / 1000.0,
                    h.max_kbps / 1000,
                    if h.flags & proto::HOST_STATS_ADAPTIVE != 0 { " (auto)" } else { "" },
                    rtt_us as f64 / 1000.0,
                    h.encode_avg_x10ms as f64 / 10.0,
                    shared.decode_us_last.load(Ordering::Relaxed) as f64 / 1000.0,
                );
                (st_shown, st_at) = (shown, Instant::now());
                notice("stats", line);
            }
            Ok(Message::Pong { client_time_us, .. }) => rtt_us = (epoch.elapsed().as_micros() as u64).saturating_sub(client_time_us),
            Ok(_) => {}
            Err(e) => tracing::debug!("bad datagram: {e}"),
        }
    }
}

fn video_loop(mut v: video::Video, rx: Receiver<proto::Frame>, shared: Arc<Shared>, ended: Arc<dyn Fn(String) + Send + Sync>) {
    let mut errors = 0u32;
    while shared.running.load(Ordering::Acquire) {
        if let Some(size) = shared.window_size.lock().unwrap().take() {
            if let Err(e) = v.resize(size) {
                tracing::warn!("resize failed: {e:#}");
            }
        }
        let frame = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(f) => f,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                v.redraw();
                continue;
            }
            Err(_) => return,
        };
        // Decode everything queued (references), present only the newest picture.
        let mut batch = vec![frame];
        while let Ok(f) = rx.try_recv() {
            batch.push(f);
        }
        let t = Instant::now();
        let mut shown = None;
        for f in &batch {
            match v.decode(&f.data) {
                Ok(Some(pic)) => shown = Some(pic),
                Ok(None) => {}
                Err(e) => {
                    errors += 1;
                    tracing::warn!("decode error: {e:#}");
                    shared.need_idr.store(true, Ordering::Release);
                    if errors > 50 {
                        ended(format!("Video decoding failed: {e:#}"));
                        return;
                    }
                }
            }
        }
        let us = t.elapsed().as_micros() as u32;
        shared.decode_us_last.store(us, Ordering::Relaxed);
        shared.decode_us_sum.fetch_add(us as u64, Ordering::Relaxed);
        shared.decode_n.fetch_add(1, Ordering::Relaxed);
        shared.decode_us_max.fetch_max(us, Ordering::Relaxed);
        if let Some(pic) = shown {
            match v.present(&pic) {
                Ok(()) => {
                    shared.frames_shown.fetch_add(1, Ordering::Relaxed);
                    errors = 0;
                }
                Err(e) => tracing::warn!("present failed: {e:#}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::store::Settings;

    #[test]
    fn codec_choice() {
        let s = |codec: &str, learned: bool| Settings { codec: codec.into(), auto_h264: learned, ..Default::default() };
        assert_eq!(super::hello_codecs(&s("h264", false)), vec!["h264"]);
        assert_eq!(super::hello_codecs(&s("auto", true)), vec!["h264"]);
        assert!(super::hello_codecs(&s("hevc", true)).contains(&"h264".to_string()));
    }
}
