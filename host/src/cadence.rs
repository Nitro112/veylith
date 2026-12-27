//! Stream cadence: how the game's frames map onto the stream's encode slots.
//!
//! DXGI duplication yields one frame per DWM composition that changed the
//! virtual display, stamped with its present time (`LastPresentTime`). DWM
//! composes the virtual display faster than the session rate (measured
//! ~169 updates/s with an unthrottled source on a 170 Hz desktop), so [`crate::pacer::FramePacer`] encodes on a fixed grid
//! of 1/fps and keeps only the newest frame of each slot.
//!
//! A game presenting at about the session rate, but not in step with the
//! grid (no shared vsync: e.g. presents with tearing, or frame generation
//! pacing its own real/generated pairs), lands 0 or 2 frames in some slots:
//! 0 = the client shows the previous picture again, 2 = one frame never
//! reaches the client. Either is visible judder that the game's own monitor
//! does not show. This module counts it per stats window.
//!
//! Pattern: one character per slot, oldest first: the number of captured
//! frames since the previous encode ('1' = ideal, '2'+ = frames dropped,
//! '0' = slot without a new frame, '+' = more than 9).

use std::time::Instant;

/// Slots kept for the pattern string.
const PATTERN_LEN: usize = 90;

#[derive(Debug)]
pub struct Cadence {
    period_s: f64,
    last_present_us: Option<i64>,
    present_intervals_us: Vec<u64>,
    captured: u64,
    folded: u64,
    since_encode: u32,
    last_encode: Option<Instant>,
    encoded: u64,
    empty_slots: u64,
    dropped: u64,
    pattern: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub struct CadenceSummary {
    /// Frames captured (DWM updates of the virtual display).
    pub captured: u64,
    /// Extra desktop updates folded into captured frames (`AccumulatedFrames - 1`).
    pub folded: u64,
    pub present_p50_us: u64,
    pub present_p99_us: u64,
    pub encoded: u64,
    /// Slots in which no new frame arrived (client repeats a picture).
    pub empty_slots: u64,
    /// Captured frames replaced by a newer one before their slot (never sent).
    pub dropped: u64,
    pub pattern: String,
}

impl Cadence {
    pub fn new(fps: u32) -> Self {
        Self {
            period_s: 1.0 / fps.max(1) as f64,
            last_present_us: None,
            present_intervals_us: Vec::new(),
            captured: 0,
            folded: 0,
            since_encode: 0,
            last_encode: None,
            encoded: 0,
            empty_slots: 0,
            dropped: 0,
            pattern: Vec::new(),
        }
    }

    /// A captured frame: DWM present time in µs and `AccumulatedFrames`.
    pub fn on_capture(&mut self, present_us: i64, accumulated: u32) {
        self.captured += 1;
        self.since_encode += 1;
        self.folded += accumulated.saturating_sub(1) as u64;
        if let Some(prev) = self.last_present_us {
            let d = (present_us - prev).max(0) as u64;
            if d <= 500_000 {
                self.present_intervals_us.push(d);
            }
        }
        self.last_present_us = Some(present_us);
    }

    /// A frame was encoded at `now`.
    pub fn on_encode(&mut self, now: Instant) {
        self.encoded += 1;
        let n = std::mem::take(&mut self.since_encode);
        self.dropped += n.saturating_sub(1) as u64;
        if let Some(prev) = self.last_encode {
            let slots = ((now - prev).as_secs_f64() / self.period_s).round() as u64;
            // Longer gaps are pauses (static screen, no client), not cadence.
            if (2..=30).contains(&slots) {
                self.empty_slots += slots - 1;
                for _ in 1..slots {
                    self.push(b'0');
                }
            }
        }
        self.push(if n <= 9 { b'0' + n as u8 } else { b'+' });
        self.last_encode = Some(now);
    }

    fn push(&mut self, c: u8) {
        self.pattern.push(c);
        if self.pattern.len() > PATTERN_LEN {
            self.pattern.remove(0);
        }
    }

    /// Summary of the window; resets the window counters.
    pub fn take(&mut self) -> CadenceSummary {
        let mut v = std::mem::take(&mut self.present_intervals_us);
        v.sort_unstable();
        let pick = |p: f64| v.get(((v.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0);
        let s = CadenceSummary {
            captured: self.captured,
            folded: self.folded,
            present_p50_us: pick(0.5),
            present_p99_us: pick(0.99),
            encoded: self.encoded,
            empty_slots: self.empty_slots,
            dropped: self.dropped,
            pattern: String::from_utf8_lossy(&self.pattern).into_owned(),
        };
        self.captured = 0;
        self.folded = 0;
        self.encoded = 0;
        self.empty_slots = 0;
        self.dropped = 0;
        self.pattern.clear();
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms(x: f64) -> Duration {
        Duration::from_secs_f64(x / 1000.0)
    }

    #[test]
    fn source_in_step_with_grid_is_all_ones() {
        let mut c = Cadence::new(60);
        let t0 = Instant::now();
        for k in 0..30 {
            c.on_capture((k as f64 * 16_667.0) as i64, 1);
            c.on_encode(t0 + ms(k as f64 * 16.667));
        }
        let s = c.take();
        assert_eq!((s.encoded, s.empty_slots, s.dropped), (30, 0, 0));
        assert_eq!(s.pattern, "1".repeat(30));
        assert_eq!(s.present_p50_us, 16_667);
    }

    #[test]
    fn faster_source_counts_drops() {
        // 120 fps source on a 60 fps grid: 2 captures per slot, one dropped.
        let mut c = Cadence::new(60);
        let t0 = Instant::now();
        for k in 0..10 {
            c.on_capture(k * 16_667, 1);
            c.on_capture(k * 16_667 + 8_333, 1);
            c.on_encode(t0 + ms(k as f64 * 16.667));
        }
        let s = c.take();
        assert_eq!(s.dropped, 10);
        assert_eq!(s.pattern, "2".repeat(10));
    }

    #[test]
    fn empty_slots_show_as_zeros() {
        // Encodes at slots 0, 1, 3 (slot 2 had no new frame), 4.
        let mut c = Cadence::new(60);
        let t0 = Instant::now();
        for slot in [0.0, 1.0, 3.0, 4.0] {
            c.on_capture((slot * 16_667.0) as i64, 1);
            c.on_encode(t0 + ms(slot * 16.667));
        }
        let s = c.take();
        assert_eq!(s.empty_slots, 1);
        assert_eq!(s.pattern, "11011");
        assert_eq!(c.take().encoded, 0);
    }

    #[test]
    fn long_pause_is_not_counted() {
        let mut c = Cadence::new(60);
        let t0 = Instant::now();
        c.on_capture(0, 1);
        c.on_encode(t0);
        c.on_capture(2_000_000, 2);
        c.on_encode(t0 + Duration::from_secs(2));
        let s = c.take();
        assert_eq!((s.empty_slots, s.folded), (0, 1));
        assert_eq!(s.pattern, "11");
        assert_eq!(s.present_p50_us, 0); // the pause is not an interval
    }
}
