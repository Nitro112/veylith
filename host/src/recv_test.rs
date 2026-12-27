//! `veylith-host recv-test`: a Dev stream v0 client used to verify the sender
//! without a TV. Same reassembly rules as the Android client; writes the
//! received access units to an .h264 file for ffprobe.

use std::io::Write;
use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use veylith_protocol::{self as proto, Message, Reassembler};

use veylith_session_security::media_link::{MediaLink, RecvStats};

pub struct Options {
    pub host: SocketAddr,
    pub seconds: f64,
    pub out: PathBuf,
    /// Drop every Nth datagram to exercise loss recovery (0 = none).
    pub drop_every: u64,
    /// Send a synthetic controller pattern (A held, then released) and
    /// re-send every 100 ms like the Android client.
    pub input_test: bool,
    /// INPUT_TEXT sent (3 times, as clients do) 3 s into the run (Desktop sessions).
    pub type_text: Option<String>,
}

pub fn run(opts: &Options) -> Result<()> {
    let socket = UdpSocket::bind(if opts.host.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
    run_with(opts, &MediaLink::plain(socket))
}

/// Receives over `link` (plain v0 or sealed v1 media).
pub fn run_with(opts: &Options, link: &MediaLink) -> Result<()> {
    link.socket().set_read_timeout(Some(Duration::from_millis(50)))?;
    let mut rstats = RecvStats::default();
    let mut file = std::io::BufWriter::new(std::fs::File::create(&opts.out)?);
    let mut r = Reassembler::new();
    let mut buf = vec![0u8; 2048];
    let mut out = Vec::new();
    let epoch = Instant::now();
    let now_us = || epoch.elapsed().as_micros() as u64;

    let mut last_hello = Instant::now() - Duration::from_secs(10);
    let mut last_idr_req = Instant::now() - Duration::from_secs(10);
    let (mut datagrams, mut bytes, mut frames, mut keyframes, mut idr_reqs) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut rtts_us: Vec<u64> = Vec::new();
    let mut info = None;
    let mut first_frame_at = None;
    let (mut audio_packets, mut audio_frames, mut audio_gaps) = (0u64, 0u64, 0u64);
    let mut audio_last_seq: Option<u32> = None;
    let mut audio_pcm: Vec<u8> = Vec::new();
    let (mut opus, mut opus_pcm, mut opus_buf, mut opus_bytes): (Option<veylith_audio::opus::Decoder>, Vec<i16>, Vec<u8>, u64) = (None, Vec::new(), Vec::new(), 0);

    let mut rumbles = 0u64;
    let mut last_input = Instant::now();
    let mut input_seq = 0u32;
    let end = Instant::now() + Duration::from_secs_f64(opts.seconds);
    let mut text_sends = 0;
    while Instant::now() < end {
        if let Some(t) = opts.type_text.as_ref().filter(|_| text_sends < 3 && epoch.elapsed() >= Duration::from_millis(3000 + 100 * text_sends)) {
            proto::encode(&Message::InputText { seq: 1, text: t.clone() }, &mut out);
            link.send_to(&out, opts.host)?;
            text_sends += 1;
            if text_sends == 3 {
                println!("INPUT_TEXT sent 3 times: {t:?}");
            }
        }
        if opts.input_test && last_input.elapsed() >= Duration::from_millis(100) {
            // A + right stick held during the middle third of the run.
            let t = epoch.elapsed().as_secs_f64() / opts.seconds;
            let held = (0.33..0.66).contains(&t);
            input_seq += 1;
            let g = proto::GamepadState {
                pad: 0,
                connected: t < 0.9,
                seq: input_seq,
                buttons: if held { 0x1000 } else { 0 },
                rx: if held { 20000 } else { 0 },
                ..Default::default()
            };
            proto::encode(&Message::InputGamepad(g), &mut out);
            link.send_to(&out, opts.host)?;
            // Desktop sessions: mouse 20 px right per 100 ms and a Shift tap while "held" (harmless);
            // other sessions ignore these.
            proto::encode(&Message::InputMouse(proto::MouseInput { seq: input_seq, dx: if held { 20 } else { 0 }, ..Default::default() }), &mut out);
            link.send_to(&out, opts.host)?;
            let shift = proto::KeyEvent { code: 0x2A /* left Shift */, down: held };
            proto::encode(&Message::InputKey(proto::KeyInput { last_seq: input_seq, events: vec![shift], held: if held { vec![0x2A] } else { vec![] } }), &mut out);
            link.send_to(&out, opts.host)?;
            last_input = Instant::now();
        }
        if last_hello.elapsed() >= Duration::from_secs(1) {
            proto::encode(&Message::Hello { max_width: 3840, max_height: 2160, max_fps: 120, codecs: 1 }, &mut out);
            link.send_to(&out, opts.host)?;
            proto::encode(&Message::Ping { client_time_us: now_us() }, &mut out);
            link.send_to(&out, opts.host)?;
            last_hello = Instant::now();
        }
        if r.waiting_for_idr() && last_idr_req.elapsed() >= Duration::from_millis(100) {
            proto::encode(&Message::IdrRequest { last_good_frame_id: r.last_good_frame() }, &mut out);
            link.send_to(&out, opts.host)?;
            last_idr_req = Instant::now();
            idr_reqs += 1;
        }
        let Ok(Some((datagram, _))) = link.recv(&mut buf, &mut rstats) else { continue };
        datagrams += 1;
        bytes += datagram.len() as u64;
        if opts.drop_every > 0 && datagrams % opts.drop_every == 0 {
            continue;
        }
        let decoded = proto::decode(datagram);
        let frame = match &decoded {
            Ok(Message::Video(f)) => r.push(f),
            Ok(Message::VideoFec(f)) => r.push_fec(f),
            _ => None,
        };
        match decoded {
            Ok(Message::Video(_) | Message::VideoFec(_)) => {
                if let Some(frame) = frame {
                    frames += 1;
                    keyframes += frame.keyframe as u64;
                    first_frame_at.get_or_insert(epoch.elapsed());
                    file.write_all(&frame.data)?;
                }
            }
            Ok(Message::StreamInfo { width, height, fps, codec, bitrate_kbps }) => {
                if info.is_none() {
                    println!("stream info: {width}x{height}@{fps} codec {codec} {bitrate_kbps} kbps");
                }
                info = Some((width, height, fps));
            }
            Ok(Message::Audio { seq, frames, payload, codec, .. }) => {
                if let Some(last) = audio_last_seq {
                    if seq != u32::wrapping_add(last, 1) {
                        audio_gaps += 1;
                    }
                }
                audio_last_seq = Some(seq);
                audio_packets += 1;
                audio_frames += frames as u64;
                if codec == proto::AUDIO_CODEC_OPUS {
                    // Decoded so the WAV and level checks work the same for both codecs.
                    if opus.is_none() {
                        opus = veylith_audio::opus::Decoder::new(48_000, 2).ok();
                        println!("audio codec: Opus");
                    }
                    if let Some(d) = opus.as_mut() {
                        if d.decode(Some(payload), frames as usize, &mut opus_pcm).is_ok() {
                            opus_bytes += payload.len() as u64;
                            proto::pcm_s16le_bytes(&opus_pcm, &mut opus_buf);
                            audio_pcm.extend_from_slice(&opus_buf);
                        }
                    }
                } else {
                    audio_pcm.extend_from_slice(payload);
                }
            }
            Ok(Message::Pong { client_time_us, .. }) => rtts_us.push(now_us().saturating_sub(client_time_us)),
            Ok(Message::HostStats(h)) => {
                println!(
                    "HOST_STATS game {:.1} fps, stream {:.1} fps, bitrate {} / {} kbit/s (sent {}), encode avg {:.1} max {:.1} ms{}",
                    h.game_fps_x10 as f64 / 10.0, h.stream_fps_x10 as f64 / 10.0, h.bitrate_kbps, h.max_kbps, h.sent_kbps,
                    h.encode_avg_x10ms as f64 / 10.0, h.encode_max_x10ms as f64 / 10.0,
                    if h.flags & veylith_protocol::HOST_STATS_ADAPTIVE != 0 { ", automatic" } else { "" }
                );
            }
            Ok(Message::Rumble { pad, large, small, seq }) => {
                rumbles += 1;
                if rumbles <= 3 || (large, small) == (0, 0) {
                    println!("RUMBLE pad {pad} large {large} small {small} seq {seq}");
                }
            }
            Ok(_) => {}
            Err(e) => eprintln!("bad datagram: {e}"),
        }
    }
    if rumbles > 0 {
        println!("rumble: {rumbles} RUMBLE messages");
    }
    file.flush()?;
    let secs = opts.seconds;
    if audio_packets > 0 {
        let wav = opts.out.with_extension("wav");
        write_wav(&wav, &audio_pcm)?;
        println!(
            "audio: {audio_packets} packets, {:.2} s of audio, {audio_gaps} sequence gaps, written to {}",
            audio_frames as f64 / 48_000.0,
            wav.display()
        );
        if opus_bytes > 0 {
            println!("audio: Opus {:.0} kbit/s average payload", opus_bytes as f64 * 8.0 / (audio_frames as f64 / 48_000.0).max(0.001) / 1000.0);
        }
    }
    rtts_us.sort_unstable();
    println!(
        "received {datagrams} datagrams, {:.2} Mbit/s; {frames} frames decodable ({:.1} fps), {keyframes} keyframes; \
         first frame after {:?}; reassembly {:?}; IDR requests sent {idr_reqs}; network RTT median {} us; \
         rejected (unauthenticated) datagrams {}",
        bytes as f64 * 8.0 / secs / 1e6,
        frames as f64 / secs,
        first_frame_at,
        r.stats,
        rtts_us.get(rtts_us.len() / 2).copied().unwrap_or(0),
        rstats.rejected,
    );
    Ok(())
}

/// 48 kHz stereo s16le WAV.
fn write_wav(path: &std::path::Path, pcm: &[u8]) -> Result<()> {
    let mut h = Vec::with_capacity(44 + pcm.len());
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&48_000u32.to_le_bytes());
    h.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    h.extend_from_slice(&4u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    h.extend_from_slice(pcm);
    std::fs::write(path, h)?;
    Ok(())
}
