//! Re-chunks captured PCM into fixed 5 ms packets (PROTOCOL.md AUDIO).
//!
//! Pure logic, no I/O, so it is unit-tested without audio hardware.
//!
//! Timing model
//! * Each pushed chunk carries the host time (µs) of its first sample. While
//!   chunks keep arriving contiguously, packet timestamps are derived from
//!   the sample count since the last *anchor* (so they advance by exactly
//!   5000 µs); the packetizer re-anchors on the capture timestamp whenever its
//!   buffer is empty (packet boundary), which removes slow clock drift.
//! * Timestamps never go backwards: data that arrives "late" (its timestamp
//!   lies before the end of what was already emitted, e.g. right after a
//!   silence fill) is appended after it.
//! * Silence: if capture delivers nothing (process loopback on this host
//!   keeps delivering dithered buffers, but that is not guaranteed),
//!   [`Packetizer::tick`] is called regularly with the current
//!   time; when no data covered a whole packet interval beyond the latency
//!   allowance, the pending partial packet is zero-padded and whole silent
//!   packets are emitted up to `now - latency_allowance`, so the client's
//!   audio clock keeps running. A gap between two pushed chunks larger than
//!   the allowance is filled the same way.

/// Output sample rate (Hz).
pub const SAMPLE_RATE: u32 = 48_000;
/// Output channel count (interleaved).
pub const CHANNELS: usize = 2;
/// Frames per packet: 5 ms at 48 kHz.
pub const PACKET_FRAMES: usize = 240;
/// Interleaved samples per packet.
pub const PACKET_SAMPLES: usize = PACKET_FRAMES * CHANNELS;
/// Packet duration in µs.
pub const PACKET_US: u64 = 5_000;
/// Default latency allowance: how far behind "now" capture data may lag
/// before the gap is treated as silence.
pub const DEFAULT_LATENCY_ALLOWANCE_US: u64 = 20_000;

/// One 5 ms packet of interleaved 48 kHz stereo samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet<'a> {
    /// Increments per packet, wraps.
    pub seq: u32,
    /// Host time (µs, QPC-based) of the first sample.
    pub timestamp_us: u64,
    /// Exactly [`PACKET_SAMPLES`] interleaved samples.
    pub samples: &'a [i16],
    /// True when the whole packet is synthesised silence (no captured data).
    pub silence_filled: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PacketizerStats {
    pub packets: u64,
    /// Packets that are entirely synthesised silence.
    pub silence_filled_packets: u64,
    /// Zero frames appended to complete a partial packet before a gap.
    pub padded_frames: u64,
    /// Chunks whose timestamp lay before the end of already emitted audio.
    pub late_chunks: u64,
}

pub struct Packetizer {
    latency_us: u64,
    started: bool,
    /// Host time of frame 0 since the last re-anchor.
    anchor_us: u64,
    /// Frames emitted since the anchor.
    emitted_frames: u64,
    /// Pending samples (< one packet after each call).
    buf: Vec<i16>,
    seq: u32,
    pub stats: PacketizerStats,
}

impl Default for Packetizer {
    fn default() -> Self {
        Self::new(DEFAULT_LATENCY_ALLOWANCE_US)
    }
}

fn frames_to_us(frames: u64) -> u64 {
    frames * 1_000_000 / SAMPLE_RATE as u64
}

impl Packetizer {
    pub fn new(latency_allowance_us: u64) -> Self {
        Self {
            latency_us: latency_allowance_us,
            started: false,
            anchor_us: 0,
            emitted_frames: 0,
            buf: Vec::with_capacity(PACKET_SAMPLES * 4),
            seq: 0,
            stats: PacketizerStats::default(),
        }
    }

    fn buffered_frames(&self) -> u64 {
        (self.buf.len() / CHANNELS) as u64
    }

    /// Host time just after the last emitted or buffered sample.
    fn end_us(&self) -> u64 {
        self.anchor_us + frames_to_us(self.emitted_frames + self.buffered_frames())
    }

    fn reanchor(&mut self, ts_us: u64) {
        debug_assert!(self.buf.is_empty());
        self.anchor_us = ts_us;
        self.emitted_frames = 0;
    }

    fn emit(&mut self, samples: &[i16], silence_filled: bool, out: &mut impl FnMut(&Packet<'_>)) {
        debug_assert_eq!(samples.len(), PACKET_SAMPLES);
        let p = Packet {
            seq: self.seq,
            timestamp_us: self.anchor_us + frames_to_us(self.emitted_frames),
            samples,
            silence_filled,
        };
        out(&p);
        self.seq = self.seq.wrapping_add(1);
        self.emitted_frames += PACKET_FRAMES as u64;
        self.stats.packets += 1;
        self.stats.silence_filled_packets += silence_filled as u64;
    }

    /// Zero-pads the pending partial packet and emits silent packets until
    /// less than one packet interval remains before `target_us`.
    fn fill_to(&mut self, target_us: u64, out: &mut impl FnMut(&Packet<'_>)) {
        if !self.buf.is_empty() {
            let pad = PACKET_SAMPLES - self.buf.len();
            self.stats.padded_frames += (pad / CHANNELS) as u64;
            let mut b = std::mem::take(&mut self.buf);
            b.resize(PACKET_SAMPLES, 0);
            self.emit(&b, false, out);
            b.clear();
            self.buf = b;
        }
        const ZEROS: [i16; PACKET_SAMPLES] = [0; PACKET_SAMPLES];
        while self.end_us() + PACKET_US <= target_us {
            self.emit(&ZEROS, true, out);
        }
    }

    /// Feeds captured interleaved stereo samples whose first sample was
    /// played/captured at host time `timestamp_us`. Emits every completed
    /// packet through `out`.
    pub fn push(&mut self, samples: &[i16], timestamp_us: u64, mut out: impl FnMut(&Packet<'_>)) {
        let samples = &samples[..samples.len() - samples.len() % CHANNELS];
        if samples.is_empty() {
            return;
        }
        if !self.started {
            self.started = true;
            self.reanchor(timestamp_us);
        } else {
            let end = self.end_us();
            if timestamp_us >= end + self.latency_us {
                // Data is missing between `end` and this chunk.
                self.fill_to(timestamp_us, &mut out);
                self.reanchor(timestamp_us);
            } else if self.buf.is_empty() {
                if timestamp_us < end {
                    self.stats.late_chunks += 1;
                }
                // Packet boundary: follow the capture clock, never backwards.
                self.reanchor(timestamp_us.max(end));
            }
        }

        let mut rest = samples;
        if !self.buf.is_empty() {
            let need = PACKET_SAMPLES - self.buf.len();
            let take = need.min(rest.len());
            self.buf.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.buf.len() == PACKET_SAMPLES {
                let b = std::mem::take(&mut self.buf);
                self.emit(&b, false, &mut out);
                self.buf = b;
                self.buf.clear();
            }
        }
        let (packets, tail) = rest.as_chunks::<PACKET_SAMPLES>();
        for c in packets {
            self.emit(c, false, &mut out);
        }
        self.buf.extend_from_slice(tail);
    }

    /// Call regularly (every few ms) with the current host time. Emits
    /// silence when capture has delivered nothing for at least one packet
    /// interval beyond the latency allowance.
    pub fn tick(&mut self, now_us: u64, mut out: impl FnMut(&Packet<'_>)) {
        let target = now_us.saturating_sub(self.latency_us);
        if !self.started {
            self.started = true;
            self.reanchor(target);
            return;
        }
        if target >= self.end_us() + PACKET_US {
            self.fill_to(target, &mut out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone)]
    struct Owned {
        seq: u32,
        ts: u64,
        samples: Vec<i16>,
        silence: bool,
    }

    fn collect(v: &mut Vec<Owned>) -> impl FnMut(&Packet<'_>) + '_ {
        |p| v.push(Owned { seq: p.seq, ts: p.timestamp_us, samples: p.samples.to_vec(), silence: p.silence_filled })
    }

    fn ramp(start: i16, frames: usize) -> Vec<i16> {
        (0..frames * CHANNELS).map(|i| start.wrapping_add(i as i16)).collect()
    }

    fn check_sequence(v: &[Owned]) {
        for w in v.windows(2) {
            assert_eq!(w[1].seq, w[0].seq.wrapping_add(1), "consecutive seq");
            assert!(w[1].ts >= w[0].ts + PACKET_US, "timestamps advance by >= 5 ms: {} -> {}", w[0].ts, w[1].ts);
        }
        assert!(v.iter().all(|p| p.samples.len() == PACKET_SAMPLES));
    }

    #[test]
    fn exact_10ms_chunks_become_5ms_packets() {
        let mut p = Packetizer::default();
        let mut v = Vec::new();
        let mut all = Vec::new();
        for i in 0..10u64 {
            let s = ramp((i * 960) as i16, 480);
            all.extend_from_slice(&s);
            p.push(&s, 1_000_000 + i * 10_000, collect(&mut v));
        }
        assert_eq!(v.len(), 20);
        check_sequence(&v);
        for (i, pk) in v.iter().enumerate() {
            assert_eq!(pk.ts, 1_000_000 + i as u64 * PACKET_US);
            assert!(!pk.silence);
        }
        let joined: Vec<i16> = v.iter().flat_map(|p| p.samples.clone()).collect();
        assert_eq!(joined, all);
        assert_eq!(p.stats.silence_filled_packets, 0);
    }

    #[test]
    fn odd_chunk_sizes_are_rechunked_contiguously() {
        let mut p = Packetizer::default();
        let mut v = Vec::new();
        let mut all = Vec::new();
        let mut ts = 5_000_000u64;
        let mut frame = 0usize;
        for n in [100usize, 37, 441, 240, 1, 700, 81] {
            let s = ramp(frame as i16, n);
            all.extend_from_slice(&s);
            p.push(&s, ts, collect(&mut v));
            frame += n;
            ts += frames_to_us(n as u64);
        }
        assert_eq!(v.len(), frame / PACKET_FRAMES);
        check_sequence(&v);
        let joined: Vec<i16> = v.iter().flat_map(|p| p.samples.clone()).collect();
        assert_eq!(&joined[..], &all[..joined.len()]);
        assert_eq!(v[0].ts, 5_000_000);
        assert_eq!(v[1].ts, 5_005_000);
    }

    #[test]
    fn ticks_without_any_data_produce_realtime_silence() {
        let mut p = Packetizer::default();
        let mut v = Vec::new();
        for now in (0..=200_000u64).step_by(1_000) {
            p.tick(10_000_000 + now, collect(&mut v));
        }
        // First tick anchors at now - 20 ms; then one packet per 5 ms.
        assert_eq!(v.len(), 40);
        check_sequence(&v);
        assert!(v.iter().all(|p| p.silence && p.samples.iter().all(|&s| s == 0)));
        assert_eq!(v[0].ts, 10_000_000 - DEFAULT_LATENCY_ALLOWANCE_US);
        assert_eq!(p.stats.silence_filled_packets, 40);
    }

    #[test]
    fn jittery_but_continuous_capture_never_fills() {
        let mut p = Packetizer::default();
        let mut v = Vec::new();
        let t0 = 1_000_000u64;
        // 10 ms chunks; each arrives at end-of-chunk + 0..9 ms of jitter.
        let mut next_chunk = 0u64;
        for now in (t0..t0 + 1_000_000).step_by(1_000) {
            let chunk_ts = t0 + next_chunk * 10_000;
            let jitter = (next_chunk * 7919) % 10 * 1_000;
            if now >= chunk_ts + 10_000 + jitter {
                p.push(&ramp(1, 480), chunk_ts, collect(&mut v));
                next_chunk += 1;
            }
            if next_chunk > 0 {
                // (Ticks before the first chunk would legitimately emit silence.)
                p.tick(now, collect(&mut v));
            }
        }
        assert!(v.len() > 150);
        check_sequence(&v);
        assert_eq!(p.stats.silence_filled_packets, 0);
        assert_eq!(p.stats.padded_frames, 0);
    }

    #[test]
    fn stop_mid_packet_pads_then_fills_then_resumes() {
        let mut p = Packetizer::default();
        let mut v = Vec::new();
        let t0 = 2_000_000u64;
        p.push(&ramp(1, 300), t0, collect(&mut v)); // 1 packet + 60 frames pending
        assert_eq!(v.len(), 1);
        // No data for 100 ms.
        for now in (t0..=t0 + 100_000).step_by(1_000) {
            p.tick(now, collect(&mut v));
        }
        assert!(!v[1].silence, "second packet carries the 60-frame tail");
        assert_eq!(&v[1].samples[..120], &ramp(1, 300)[480..]);
        assert!(v[1].samples[120..].iter().all(|&s| s == 0));
        assert_eq!(p.stats.padded_frames, 180);
        assert!(v[2..].iter().all(|p| p.silence));
        // emitted audio ends at now - 20 ms, within one packet
        let end = v.last().unwrap().ts + PACKET_US;
        assert!(end <= t0 + 80_000 && end + PACKET_US > t0 + 80_000, "end {end}");
        // Capture resumes with a timestamp slightly earlier than what was filled.
        let n = v.len();
        p.push(&ramp(7, 240), end - 3_000, collect(&mut v));
        assert_eq!(v.len(), n + 1);
        assert_eq!(v[n].ts, end, "late data is placed after emitted silence");
        assert_eq!(p.stats.late_chunks, 1);
        check_sequence(&v);
    }

    #[test]
    fn gap_between_pushes_is_filled_and_reanchored() {
        let mut p = Packetizer::default();
        let mut v = Vec::new();
        p.push(&ramp(1, 480), 0, collect(&mut v));
        p.push(&ramp(1, 480), 60_000, collect(&mut v)); // 50 ms gap, no ticks
        check_sequence(&v);
        let silent = v.iter().filter(|p| p.silence).count();
        assert_eq!(silent, 10);
        assert_eq!(v[v.len() - 2].ts, 60_000);
        assert_eq!(v.len(), 2 + 10 + 2);
    }

    #[test]
    fn small_timestamp_jitter_does_not_insert_silence() {
        let mut p = Packetizer::default();
        let mut v = Vec::new();
        p.push(&ramp(1, 480), 0, collect(&mut v));
        p.push(&ramp(1, 480), 12_000, collect(&mut v)); // 2 ms later than expected
        p.push(&ramp(1, 480), 19_000, collect(&mut v)); // 3 ms early → clamped
        assert_eq!(v.len(), 6);
        assert_eq!(p.stats.silence_filled_packets, 0);
        assert_eq!(v[2].ts, 12_000);
        assert_eq!(v[4].ts, 22_000);
        check_sequence(&v);
    }
}
