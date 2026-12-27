//! Virtual controllers fed by client input (PROTOCOL.md INPUT_GAMEPAD).
//!
//! [`PadManager`] owns up to four virtual pads, applies sequence ordering,
//! plugs a pad on first use, unplugs it when the client reports the
//! controller removed, and neutralises a pad that stops receiving updates so
//! buttons never stick after a network loss. The driver side is behind
//! [`VirtualPadBackend`]; [`vigem::ViGEmBackend`] is the first implementation.

pub mod vigem;

use std::time::{Duration, Instant};

use veylith_protocol::{GamepadState, MAX_PADS, seq_newer};
use tracing::{info, warn};

/// Neutralise a pad after this long without packets (client re-sends every 100 ms).
pub const INPUT_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("virtual controller backend unavailable: {0}")]
    Unavailable(String),
    #[error("virtual controller error: {0}")]
    Backend(String),
}

pub type Result<T> = std::result::Result<T, InputError>;

/// XInput-layout report applied to a virtual pad.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PadReport {
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub lx: i16,
    pub ly: i16,
    pub rx: i16,
    pub ry: i16,
}

impl From<&GamepadState> for PadReport {
    fn from(g: &GamepadState) -> Self {
        Self {
            buttons: g.buttons & !0x0800, // bit 11 is unused in XInput
            left_trigger: g.left_trigger,
            right_trigger: g.right_trigger,
            lx: g.lx,
            ly: g.ly,
            rx: g.rx,
            ry: g.ry,
        }
    }
}

pub trait VirtualPad: Send {
    fn update(&mut self, report: &PadReport) -> Result<()>;
    /// XInput user index Windows assigned, if known.
    fn user_index(&mut self) -> Option<u32>;
    /// The game's latest rumble request (large, small motor; 0-255) since the last call, if any.
    fn take_rumble(&mut self) -> Option<(u8, u8)> {
        None
    }
}

pub trait VirtualPadBackend: Send {
    fn name(&self) -> &str;
    /// Plugs a new virtual Xbox 360 controller. Dropping it unplugs it.
    fn plug(&mut self) -> Result<Box<dyn VirtualPad>>;
}

struct Slot {
    pad: Box<dyn VirtualPad>,
    last_seq: u32,
    last_packet: Instant,
    neutral: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct InputStats {
    pub packets: u64,
    pub stale: u64,
    pub timeouts: u64,
}

pub struct PadManager {
    backend: Box<dyn VirtualPadBackend>,
    slots: [Option<Slot>; MAX_PADS as usize],
    pub stats: InputStats,
}

impl PadManager {
    pub fn new(backend: Box<dyn VirtualPadBackend>) -> Self {
        Self { backend, slots: Default::default(), stats: InputStats::default() }
    }

    pub fn active_pads(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Applies one INPUT_GAMEPAD packet.
    pub fn apply(&mut self, g: &GamepadState, now: Instant) -> Result<()> {
        self.stats.packets += 1;
        let idx = g.pad as usize;
        if idx >= self.slots.len() {
            return Ok(()); // decode already rejects this; defensive
        }
        if !g.connected {
            if let Some(mut s) = self.slots[idx].take() {
                let _ = s.pad.update(&PadReport::default());
                info!(pad = g.pad, "client controller removed; virtual pad unplugged");
            }
            return Ok(());
        }
        if self.slots[idx].is_none() {
            let mut pad = self.backend.plug()?;
            let ui = pad.user_index();
            info!(pad = g.pad, backend = self.backend.name(), xinput_user = ?ui, "virtual pad plugged");
            self.slots[idx] = Some(Slot { pad, last_seq: g.seq.wrapping_sub(1), last_packet: now, neutral: true });
        }
        let slot = self.slots[idx].as_mut().expect("slot exists");
        if !seq_newer(g.seq, slot.last_seq) {
            self.stats.stale += 1;
            return Ok(());
        }
        slot.last_seq = g.seq;
        slot.last_packet = now;
        let report = PadReport::from(g);
        slot.neutral = report == PadReport::default();
        slot.pad.update(&report)
    }

    /// Rumble requests from games since the last call: (pad, large, small) per changed pad.
    pub fn take_rumble(&mut self) -> Vec<(u8, u8, u8)> {
        self.slots
            .iter_mut()
            .enumerate()
            .filter_map(|(i, s)| s.as_mut()?.pad.take_rumble().map(|(l, sm)| (i as u8, l, sm)))
            .collect()
    }

    /// Call periodically: neutralises pads that stopped receiving packets.
    pub fn tick(&mut self, now: Instant) {
        for (i, s) in self.slots.iter_mut().enumerate() {
            let Some(s) = s else { continue };
            if !s.neutral && now.duration_since(s.last_packet) > INPUT_TIMEOUT {
                warn!(pad = i, "no input for {INPUT_TIMEOUT:?}; releasing all buttons");
                if let Err(e) = s.pad.update(&PadReport::default()) {
                    warn!(pad = i, "neutralising pad failed: {e}");
                }
                s.neutral = true;
                self.stats.timeouts += 1;
            }
        }
    }

    /// XInput user index of a pad slot, if plugged.
    pub fn user_index(&mut self, pad: u8) -> Option<u32> {
        self.slots.get_mut(pad as usize)?.as_mut()?.pad.user_index()
    }

    /// Unplugs every virtual pad (session end).
    pub fn release_all(&mut self) {
        for s in self.slots.iter_mut() {
            if let Some(mut s) = s.take() {
                let _ = s.pad.update(&PadReport::default());
            }
        }
    }
}

impl Drop for PadManager {
    fn drop(&mut self) {
        self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Log {
        plugged: usize,
        reports: Vec<(usize, PadReport)>,
        dropped: usize,
    }
    struct MockPad(usize, Arc<Mutex<Log>>);
    impl VirtualPad for MockPad {
        fn update(&mut self, r: &PadReport) -> Result<()> {
            self.1.lock().unwrap().reports.push((self.0, *r));
            Ok(())
        }
        fn user_index(&mut self) -> Option<u32> {
            Some(self.0 as u32)
        }
    }
    impl Drop for MockPad {
        fn drop(&mut self) {
            self.1.lock().unwrap().dropped += 1;
        }
    }
    struct MockBackend(Arc<Mutex<Log>>);
    impl VirtualPadBackend for MockBackend {
        fn name(&self) -> &str {
            "mock"
        }
        fn plug(&mut self) -> Result<Box<dyn VirtualPad>> {
            let mut l = self.0.lock().unwrap();
            l.plugged += 1;
            Ok(Box::new(MockPad(l.plugged, self.0.clone())))
        }
    }

    fn st(pad: u8, seq: u32, buttons: u16) -> GamepadState {
        GamepadState { pad, connected: true, seq, buttons, ..Default::default() }
    }

    #[test]
    fn plugs_lazily_orders_by_seq_and_unplugs() {
        let log = Arc::new(Mutex::new(Log::default()));
        let mut m = PadManager::new(Box::new(MockBackend(log.clone())));
        let t = Instant::now();
        m.apply(&st(0, 10, 0x1000), t).unwrap();
        m.apply(&st(0, 9, 0x2000), t).unwrap(); // stale
        m.apply(&st(0, 11, 0x0000), t).unwrap();
        assert_eq!(log.lock().unwrap().plugged, 1);
        let r: Vec<u16> = log.lock().unwrap().reports.iter().map(|x| x.1.buttons).collect();
        assert_eq!(r, vec![0x1000, 0x0000]);
        assert_eq!(m.stats.stale, 1);
        m.apply(&GamepadState { pad: 0, connected: false, seq: 12, ..Default::default() }, t).unwrap();
        assert_eq!(log.lock().unwrap().dropped, 1);
        assert_eq!(m.active_pads(), 0);
    }

    #[test]
    fn timeout_releases_held_buttons_once() {
        let log = Arc::new(Mutex::new(Log::default()));
        let mut m = PadManager::new(Box::new(MockBackend(log.clone())));
        let t = Instant::now();
        m.apply(&GamepadState { lx: 30000, ..st(1, 1, 0x1000) }, t).unwrap();
        m.tick(t + Duration::from_millis(400));
        assert_eq!(log.lock().unwrap().reports.len(), 1);
        m.tick(t + Duration::from_millis(600));
        m.tick(t + Duration::from_millis(900));
        let l = log.lock().unwrap();
        assert_eq!(l.reports.len(), 2);
        assert_eq!(l.reports[1].1, PadReport::default());
        assert_eq!(m.stats.timeouts, 1);
    }

    #[test]
    fn independent_pads() {
        let log = Arc::new(Mutex::new(Log::default()));
        let mut m = PadManager::new(Box::new(MockBackend(log.clone())));
        let t = Instant::now();
        m.apply(&st(0, 1, 1), t).unwrap();
        m.apply(&st(2, 1, 2), t).unwrap();
        assert_eq!(m.active_pads(), 2);
        assert_eq!(log.lock().unwrap().plugged, 2);
    }
}
