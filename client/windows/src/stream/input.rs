//! Input back to the host, with the same loss-tolerant rules as the Android client
//! (client/android-tv/.../DesktopInput.kt, GamepadSender.kt; PROTOCOL.md INPUT_*):
//! - keys: INPUT_KEY with the last ≤8 events, the held set and a sequence; resent every 100 ms
//!   while anything is held (the host releases everything after 500 ms of silence);
//! - mouse: INPUT_MOUSE with accumulated relative motion, buttons and wheel;
//! - controllers: XInput pads 0..3 polled every 4 ms (XInputGetState), INPUT_GAMEPAD on change and
//!   every 100 ms while connected; a final disconnected packet when a pad goes away.
//!   The protocol's button bits are XInput's wButtons layout.
//! The host only acts on keys/mouse in Desktop sessions.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use veylith_protocol::{GamepadState, KeyEvent, KeyInput, MAX_HELD_KEYS, MAX_KEY_EVENTS, Message, MouseInput};
use windows::Win32::UI::Input::XboxController::{XINPUT_STATE, XINPUT_VIBRATION, XInputGetState, XInputSetState};

use super::Shared;

const KEEPALIVE: Duration = Duration::from_millis(100);
const PAD_POLL: Duration = Duration::from_millis(4);

#[derive(Default)]
struct State {
    held: Vec<u16>,
    events: VecDeque<KeyEvent>,
    key_seq: u32,
    keys_dirty: bool,
    dx: i32,
    dy: i32,
    wheel: i32,
    hwheel: i32,
    buttons: u8,
    mouse_seq: u32,
    mouse_dirty: bool,
}

const RUMBLE_TIMEOUT: Duration = Duration::from_millis(300);

pub struct Input {
    state: Arc<Mutex<State>>,
    wake: Sender<bool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Input {
    pub fn start(shared: Arc<Shared>) -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let (wake, rx) = channel();
        let st = Arc::clone(&state);
        let thread = std::thread::Builder::new().name("input".into()).spawn(move || run(shared, st, rx)).ok();
        Self { state, wake, thread }
    }

    pub fn key(&self, code: u16, down: bool) {
        {
            let mut s = self.state.lock().unwrap();
            let is_held = s.held.contains(&code);
            if down == is_held {
                return; // auto-repeat or a release we never pressed
            }
            if down {
                if s.held.len() >= MAX_HELD_KEYS {
                    return;
                }
                s.held.push(code);
            } else {
                s.held.retain(|&c| c != code);
            }
            s.key_seq = s.key_seq.wrapping_add(1);
            s.events.push_back(KeyEvent { code, down });
            while s.events.len() > MAX_KEY_EVENTS {
                s.events.pop_front();
            }
            s.keys_dirty = true;
        }
        let _ = self.wake.send(true);
    }

    pub fn mouse(&self, dx: i32, dy: i32, button: Option<(u8, bool)>, wheel: i32, hwheel: i32) {
        {
            let mut s = self.state.lock().unwrap();
            s.dx += dx;
            s.dy += dy;
            s.wheel += wheel;
            s.hwheel += hwheel;
            if let Some((bit, down)) = button {
                if down { s.buttons |= bit } else { s.buttons &= !bit }
            }
            s.mouse_dirty = true;
        }
        let _ = self.wake.send(true);
    }

    pub fn release_all(&self) {
        {
            let mut s = self.state.lock().unwrap();
            for code in std::mem::take(&mut s.held) {
                s.key_seq = s.key_seq.wrapping_add(1);
                s.events.push_back(KeyEvent { code, down: false });
            }
            while s.events.len() > MAX_KEY_EVENTS {
                s.events.pop_front();
            }
            s.keys_dirty = true;
            if s.buttons != 0 {
                s.buttons = 0;
                s.mouse_dirty = true;
            }
        }
        let _ = self.wake.send(true);
    }

    pub fn stop(&mut self) {
        self.release_all();
        let _ = self.wake.send(false);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq)]
struct Pad {
    connected: bool,
    buttons: u16,
    lt: u8,
    rt: u8,
    lx: i16,
    ly: i16,
    rx: i16,
    ry: i16,
}

fn read_pad(i: u32) -> Pad {
    let mut st = XINPUT_STATE::default();
    if unsafe { XInputGetState(i, &mut st) } != 0 {
        return Pad::default();
    }
    let g = st.Gamepad;
    Pad {
        connected: true,
        buttons: g.wButtons.0,
        lt: g.bLeftTrigger,
        rt: g.bRightTrigger,
        lx: g.sThumbLX,
        ly: g.sThumbLY,
        rx: g.sThumbRX,
        ry: g.sThumbRY,
    }
}

fn set_motors(pad: u32, large: u8, small: u8) {
    // XInput speeds are u16; the host's values are the high byte (ViGEm reports 0-255).
    let v = XINPUT_VIBRATION { wLeftMotorSpeed: (large as u16) << 8 | large as u16, wRightMotorSpeed: (small as u16) << 8 | small as u16 };
    let _ = unsafe { XInputSetState(pad, &v) };
}

fn run(shared: Arc<Shared>, state: Arc<Mutex<State>>, wake: Receiver<bool>) {
    let mut applied = [(0u8, 0u8); 4];
    let mut last_keepalive = Instant::now();
    let mut pads = [Pad::default(); 4];
    let mut pad_seq = [0u32; 4];
    let mut pad_sent = [Instant::now(); 4];
    // Polling all four slots costs ~1 ms per empty slot on some systems; empty slots are re-checked once a second.
    let mut slot_checked = [Instant::now() - Duration::from_secs(5); 4];
    let mut running = true;
    while running {
        match wake.recv_timeout(PAD_POLL) {
            Ok(false) => running = false,
            Ok(true) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => running = false,
        }
        let now = Instant::now();
        let keepalive = now.duration_since(last_keepalive) >= KEEPALIVE;
        let (key_msg, mouse_msg) = {
            let mut s = state.lock().unwrap();
            let key_msg = (s.keys_dirty || (keepalive && !s.held.is_empty()))
                .then(|| KeyInput { last_seq: s.key_seq, events: s.events.iter().copied().collect(), held: s.held.clone() });
            s.keys_dirty = false;
            let mouse_msg = (s.mouse_dirty || (keepalive && s.buttons != 0)).then(|| {
                s.mouse_seq = s.mouse_seq.wrapping_add(1);
                let m = MouseInput {
                    seq: s.mouse_seq,
                    dx: s.dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    dy: s.dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    buttons: s.buttons,
                    wheel: s.wheel.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                    hwheel: s.hwheel.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                };
                (s.dx, s.dy, s.wheel, s.hwheel) = (0, 0, 0, 0);
                m
            });
            s.mouse_dirty = false;
            (key_msg, mouse_msg)
        };
        if let Some(k) = key_msg {
            shared.send(&Message::InputKey(k));
        }
        if let Some(m) = mouse_msg {
            shared.send(&Message::InputMouse(m));
        }
        if keepalive {
            last_keepalive = now;
        }
        // Rumble: apply changes; stop motors after RUMBLE_TIMEOUT without updates or when stopping.
        {
            let r = *shared.rumble.lock().unwrap();
            for i in 0..4 {
                let (l, s, at) = r[i];
                let want = if running && at.is_some_and(|t| now.duration_since(t) < RUMBLE_TIMEOUT) { (l, s) } else { (0, 0) };
                if want != applied[i] {
                    set_motors(i as u32, want.0, want.1);
                    applied[i] = want;
                }
            }
        }
        for i in 0..4 {
            if !pads[i].connected && now.duration_since(slot_checked[i]) < Duration::from_secs(1) {
                continue;
            }
            slot_checked[i] = now;
            let p = if running { read_pad(i as u32) } else { Pad::default() };
            let changed = p != pads[i];
            let resend = p.connected && now.duration_since(pad_sent[i]) >= KEEPALIVE;
            if changed || resend {
                let gone = pads[i].connected && !p.connected;
                let sends = if gone { 2 } else { 1 };
                for _ in 0..sends {
                    pad_seq[i] = pad_seq[i].wrapping_add(1);
                    shared.send(&Message::InputGamepad(GamepadState {
                        pad: i as u8,
                        connected: p.connected,
                        seq: pad_seq[i],
                        buttons: p.buttons,
                        left_trigger: p.lt,
                        right_trigger: p.rt,
                        lx: p.lx,
                        ly: p.ly,
                        rx: p.rx,
                        ry: p.ry,
                    }));
                }
                pad_sent[i] = now;
                pads[i] = p;
            }
        }
    }
}
