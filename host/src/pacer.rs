//! Frame pacing between capture and encode.
//!
//! DWM may deliver frames faster than the session rate.
//! The pacer encodes a new frame immediately if the minimum interval has
//! passed (lowest latency), otherwise holds it and encodes the newest held
//! frame as soon as the interval expires. Frames are never queued.
//!
//! Two modes (host setting `frame_pacing`):
//! * grid (default before 2026-12-26): encode slots lie on a fixed grid, so a frame that arrives early in
//!   its slot waits for the slot (up to one frame interval).
//! * event: no grid; a token bucket. One encode token accrues per interval, up to [EVENT_BURST] tokens; a frame
//!   encodes as soon as a token is there (2 ms early allowed). A source at or below the session rate is encoded as
//!   it arrives, also right after a late frame; the long-run rate never exceeds the session rate. (A first version
//!   with a minimum gap of interval − 4 ms let a 170 Hz desktop source through at ~75 fps.)

use std::time::{Duration, Instant};

/// A frame arriving this early relative to its slot still takes the slot, so
/// a source running at the target rate is never throttled by jitter.
const SLACK: Duration = Duration::from_millis(2);

/// Event mode: most tokens kept (lets a frame through on time after a late one; long-run rate stays ≤ fps).
const EVENT_BURST: f64 = 1.25;

/// Encode slots lie on a fixed grid (`next_due += interval`), so the output
/// rate does not drift below the target when frames arrive late in a slot.
#[derive(Debug)]
pub struct FramePacer {
    interval: Duration,
    next_due: Option<Instant>,
    pending: bool,
    event: bool,
    /// Event mode: tokens and when they were last topped up.
    tokens: f64,
    tokens_at: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    EncodeNow,
    Hold,
}

impl FramePacer {
    pub fn new(fps: u32) -> Self {
        Self {
            interval: Duration::from_secs_f64(1.0 / fps as f64),
            next_due: None,
            pending: false,
            event: false,
            tokens: EVENT_BURST,
            tokens_at: None,
        }
    }

    /// Event-driven pacing (see the module docs).
    pub fn event_driven(fps: u32) -> Self {
        Self { event: true, ..Self::new(fps) }
    }

    fn ready(&self, now: Instant) -> bool {
        if self.event {
            return self.tokens_now(now) + SLACK.as_secs_f64() / self.interval.as_secs_f64() >= 1.0;
        }
        self.next_due.is_none_or(|due| now + SLACK >= due)
    }

    fn tokens_now(&self, now: Instant) -> f64 {
        let add = self.tokens_at.map_or(EVENT_BURST, |t| now.saturating_duration_since(t).as_secs_f64() / self.interval.as_secs_f64());
        (self.tokens + add).min(EVENT_BURST)
    }

    /// A new frame was captured.
    pub fn on_frame(&mut self, now: Instant) -> Decision {
        if self.ready(now) {
            self.pending = false;
            Decision::EncodeNow
        } else {
            self.pending = true;
            Decision::Hold
        }
    }

    /// No new frame arrived within the wait; encode the held frame if due.
    pub fn on_idle(&mut self, now: Instant) -> Decision {
        if self.pending && self.ready(now) {
            self.pending = false;
            Decision::EncodeNow
        } else {
            Decision::Hold
        }
    }

    pub fn mark_encoded(&mut self, now: Instant) {
        if self.event {
            self.tokens = self.tokens_now(now) - 1.0;
            self.tokens_at = Some(now);
            // When the next token (less the slack) is there, for wait_timeout.
            let need = (1.0 - self.tokens).max(0.0);
            self.next_due = Some(now + self.interval.mul_f64(need));
            return;
        }
        let next = match self.next_due {
            // Stay on the grid unless we fell more than a slot behind
            // (idle screen, stall): then restart the grid from now.
            Some(due) if now < due + self.interval => due + self.interval,
            _ => now + self.interval,
        };
        self.next_due = Some(next);
    }

    /// How long capture may block waiting for the next frame.
    pub fn wait_timeout(&self, now: Instant, max: Duration) -> Duration {
        if !self.pending {
            return max;
        }
        let due = self.next_due.map(|d| d.checked_sub(SLACK).unwrap_or(d)).unwrap_or(now);
        due.saturating_duration_since(now).min(max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_encodes_immediately() {
        let mut p = FramePacer::new(60);
        assert_eq!(p.on_frame(Instant::now()), Decision::EncodeNow);
    }

    #[test]
    fn fast_source_is_limited_and_held_frame_flushed() {
        let mut p = FramePacer::new(60);
        let t0 = Instant::now();
        assert_eq!(p.on_frame(t0), Decision::EncodeNow);
        p.mark_encoded(t0);
        let t1 = t0 + Duration::from_millis(6);
        assert_eq!(p.on_frame(t1), Decision::Hold);
        let wait = p.wait_timeout(t1, Duration::from_millis(100));
        // slot at 16.67 ms, usable from 14.67 ms
        assert!(wait <= Duration::from_millis(9) && wait > Duration::from_millis(8));
        assert_eq!(p.on_idle(t0 + Duration::from_millis(12)), Decision::Hold);
        assert_eq!(p.on_idle(t0 + Duration::from_millis(15)), Decision::EncodeNow);
        // nothing held anymore
        assert_eq!(p.on_idle(t0 + Duration::from_millis(40)), Decision::Hold);
    }

    #[test]
    fn grid_prevents_rate_drift_with_120hz_source() {
        // Frames every 8.33 ms; must encode exactly every second one.
        let mut p = FramePacer::new(60);
        let t0 = Instant::now();
        let mut encodes = 0;
        for k in 0..240u32 {
            let t = t0 + Duration::from_micros(8_333 * k as u64 + (k as u64 * 37 % 900));
            if p.on_frame(t) == Decision::EncodeNow {
                p.mark_encoded(t);
                encodes += 1;
            }
        }
        // 2 s of 120 Hz input → 120 encodes at 60 fps.
        assert!((119..=121).contains(&encodes), "encodes = {encodes}");
    }

    #[test]
    fn event_mode_never_holds_a_source_at_the_session_rate() {
        // 60 fps source with ±1.5 ms present jitter, phase unrelated to any grid: every frame encodes at once.
        let mut p = FramePacer::event_driven(60);
        let t0 = Instant::now();
        let mut held = 0;
        for k in 0..120u64 {
            let jitter = (k * 7919 % 3000) as i64 - 1500;
            let t = t0 + Duration::from_micros((16_667 * k) as u64) + Duration::from_micros((jitter + 1500) as u64);
            match p.on_frame(t) {
                Decision::EncodeNow => p.mark_encoded(t),
                Decision::Hold => held += 1,
            }
        }
        assert_eq!(held, 0);
    }

    #[test]
    fn event_mode_limits_a_fast_source() {
        // 120 Hz source: the long-run rate stays at the session rate.
        let mut p = FramePacer::event_driven(60);
        let t0 = Instant::now();
        let mut encodes = 0;
        for k in 0..240u64 {
            let t = t0 + Duration::from_micros(8_333 * k);
            if p.on_frame(t) == Decision::EncodeNow {
                p.mark_encoded(t);
                encodes += 1;
            }
        }
        assert!((119..=122).contains(&encodes), "encodes = {encodes}");
    }

    #[test]
    fn event_mode_caps_a_170hz_source_and_sends_on_time_after_a_late_frame() {
        let mut p = FramePacer::event_driven(60);
        let t0 = Instant::now();
        let mut encodes = 0;
        for k in 0..340u64 {
            let t = t0 + Duration::from_micros(5_882 * k); // 2 s at 170 Hz
            if p.on_frame(t) == Decision::EncodeNow {
                p.mark_encoded(t);
                encodes += 1;
            }
        }
        assert!((119..=122).contains(&encodes), "encodes = {encodes}");
        // A frame 6 ms late, then the next one on its normal time: both encode at once (the grid would hold
        // the second until its slot only if it came early; here the bucket allows it).
        let mut p = FramePacer::event_driven(60);
        let t0 = Instant::now();
        for (ms, want) in [(0.0, true), (16.7, true), (39.4, true), (50.0, true), (66.7, true)] {
            let t = t0 + Duration::from_secs_f64(ms / 1000.0);
            let d = p.on_frame(t);
            assert_eq!(d == Decision::EncodeNow, want, "at {ms} ms");
            if d == Decision::EncodeNow {
                p.mark_encoded(t);
            }
        }
    }

    #[test]
    fn source_at_target_rate_with_jitter_is_not_dropped() {
        let mut p = FramePacer::new(60);
        let t0 = Instant::now();
        p.on_frame(t0);
        p.mark_encoded(t0);
        // arrives 0.5 ms early
        let t1 = t0 + Duration::from_micros(16_167);
        assert_eq!(p.on_frame(t1), Decision::EncodeNow);
    }
}
