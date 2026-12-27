//! Automatic bitrate: lowers the encoder's bitrate when the client reports lost frames and raises
//! it back towards the user's choice once the stream has been clean for a while.
//!
//! The loss signal is the client's IDR_REQUEST (sent when a frame could not be reassembled; repeated
//! every 100 ms until a keyframe arrives), counted per one-second step. Lowering is quick (×0.7 at most
//! every 1.5 s), raising is slow (×1.15 every 4 s after 8 s without loss), so a link that is just at
//! its limit settles a little below it instead of oscillating. Pure logic; the stream loop applies the
//! result with `VideoEncoder::set_bitrate`.

use std::time::{Duration, Instant};

const DOWN_FACTOR: f64 = 0.7;
const UP_FACTOR: f64 = 1.15;
const DOWN_EVERY: Duration = Duration::from_millis(1500);
const UP_AFTER_CLEAN: Duration = Duration::from_secs(8);
const UP_EVERY: Duration = Duration::from_secs(4);
/// No decisions right after a (re)connect: the first IDR requests are normal start-up.
const GRACE: Duration = Duration::from_secs(3);
const MIN_FLOOR_BPS: u64 = 3_000_000;

#[derive(Debug)]
pub struct RateController {
    ceiling: u64,
    current: u64,
    last_change: Instant,
    clean_since: Instant,
    hold_until: Instant,
    losses_seen: u64,
}

impl RateController {
    pub fn new(ceiling_bps: u64, now: Instant) -> Self {
        Self {
            ceiling: ceiling_bps,
            current: ceiling_bps,
            last_change: now,
            clean_since: now,
            hold_until: now + GRACE,
            losses_seen: 0,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn current(&self) -> u64 {
        self.current
    }

    pub fn ceiling(&self) -> u64 {
        self.ceiling
    }

    fn floor(&self) -> u64 {
        (self.ceiling / 5).max(MIN_FLOOR_BPS).min(self.ceiling)
    }

    /// The user chose a new bitrate: it becomes the ceiling and the current value.
    pub fn set_ceiling(&mut self, bps: u64, now: Instant) {
        self.ceiling = bps;
        self.current = bps;
        self.last_change = now;
        self.clean_since = now;
    }

    /// A client (re)connected: ignore the start-up IDR requests.
    pub fn restart_grace(&mut self, now: Instant, losses_total: u64) {
        self.hold_until = now + GRACE;
        self.losses_seen = losses_total;
        self.clean_since = now;
    }

    /// One step (call about once a second) with the running total of loss reports. Returns the new
    /// bitrate when it changes.
    pub fn step(&mut self, now: Instant, losses_total: u64) -> Option<u64> {
        let new_losses = losses_total.saturating_sub(self.losses_seen);
        self.losses_seen = losses_total;
        if now < self.hold_until {
            self.clean_since = now;
            return None;
        }
        if new_losses > 0 {
            self.clean_since = now;
            if now.duration_since(self.last_change) >= DOWN_EVERY && self.current > self.floor() {
                self.current = ((self.current as f64 * DOWN_FACTOR) as u64).max(self.floor());
                self.last_change = now;
                return Some(self.current);
            }
            return None;
        }
        if self.current < self.ceiling
            && now.duration_since(self.clean_since) >= UP_AFTER_CLEAN
            && now.duration_since(self.last_change) >= UP_EVERY
        {
            self.current = ((self.current as f64 * UP_FACTOR) as u64).min(self.ceiling);
            self.last_change = now;
            return Some(self.current);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn lowers_on_loss_and_recovers_slowly() {
        let t0 = Instant::now();
        let mut rc = RateController::new(20_000_000, t0);
        // Start-up requests inside the grace period change nothing.
        assert_eq!(rc.step(t0 + s(1), 5), None);
        assert_eq!(rc.step(t0 + s(4), 5), None);
        // Loss: down to 14 Mbit/s at once, not again within 1.5 s.
        assert_eq!(rc.step(t0 + s(5), 8), Some(14_000_000));
        assert_eq!(rc.step(t0 + s(6), 9), None);
        assert_eq!(rc.step(t0 + s(7), 12), Some(9_800_000));
        // Clean: nothing for 8 s, then +15 % every 4 s, never above the ceiling.
        assert_eq!(rc.step(t0 + s(10), 12), None);
        assert_eq!(rc.step(t0 + s(15), 12), Some(11_270_000));
        assert_eq!(rc.step(t0 + s(16), 12), None);
        let mut t = 19;
        let mut last = rc.current();
        while let Some(b) = rc.step(t0 + s(t), 12) {
            assert!(b > last && b <= 20_000_000);
            last = b;
            t += 4;
        }
        assert_eq!(rc.current(), 20_000_000);
    }

    #[test]
    fn never_below_floor_and_user_choice_resets() {
        let t0 = Instant::now();
        let mut rc = RateController::new(20_000_000, t0);
        let mut losses = 0;
        for i in 0..40 {
            losses += 3;
            rc.step(t0 + s(4) + Duration::from_millis(1600 * i), losses);
        }
        assert_eq!(rc.current(), 4_000_000); // 20 % of the ceiling
        rc.set_ceiling(10_000_000, t0 + s(100));
        assert_eq!(rc.current(), 10_000_000);
        let mut low = RateController::new(5_000_000, t0);
        low.step(t0 + s(5), 10);
        assert_eq!(low.current(), 3_500_000);
        low.step(t0 + s(7), 20);
        assert_eq!(low.current(), 3_000_000); // absolute floor 3 Mbit/s
    }
}
