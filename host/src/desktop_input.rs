//! Keyboard and mouse for Desktop sessions (PROTOCOL.md INPUT_MOUSE / INPUT_KEY, SECURITY.md
//! "Desktop input"). The trackers turn the loss-tolerant datagrams into an ordered list of
//! [`Action`]s (pure logic, unit-tested); [`inject`] performs them with `SendInput`
//! (Microsoft Learn "SendInput", "KEYBDINPUT", "MOUSEINPUT").
//!
//! Loss handling: every INPUT_KEY repeats the last ≤ 8 events with sequence numbers (a lost
//! datagram is healed by the next one) and lists the keys held now (a lost key-up cannot leave a
//! key stuck); INPUT_MOUSE carries the full button state. Silence for [`RELEASE_AFTER`] releases
//! everything. Windows itself refuses injected input to elevated windows and the secure desktop
//! (UIPI), which is fine: those stay out of reach from the TV.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use veylith_protocol::{KeyInput, MOUSE_LEFT, MOUSE_MIDDLE, MOUSE_RIGHT, MOUSE_X1, MOUSE_X2, MouseInput};

/// No input datagram for this long: release all keys and buttons.
pub const RELEASE_AFTER: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    KeyDown(u16),
    KeyUp(u16),
    Move(i32, i32),
    /// One of the `MOUSE_*` bits.
    Button(u8, bool),
    Wheel(i32),
    HWheel(i32),
    /// One UTF-16 code unit typed as text (press and release), independent of the PC's layout.
    Char(u16),
}

/// `a` comes after `b` in u32 sequence space (wrapping).
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[derive(Debug, Default)]
pub struct KeyTracker {
    last_seq: Option<u32>,
    held: BTreeSet<u16>,
}

impl KeyTracker {
    pub fn apply(&mut self, k: &KeyInput) -> Vec<Action> {
        let mut out = Vec::new();
        if self.last_seq.is_some_and(|l| newer(l, k.last_seq)) {
            return out; // stale datagram (reordered)
        }
        let n = k.events.len() as u32;
        let first = k.last_seq.wrapping_sub(n.saturating_sub(1));
        for (i, e) in k.events.iter().enumerate() {
            let seq = first.wrapping_add(i as u32);
            if self.last_seq.is_some_and(|l| !newer(seq, l)) {
                continue; // already applied
            }
            if e.down {
                self.held.insert(e.code);
                out.push(Action::KeyDown(e.code));
            } else if self.held.remove(&e.code) {
                out.push(Action::KeyUp(e.code));
            }
        }
        // Every datagram repeats the latest events, so its sequence is the newest state seen.
        self.last_seq = Some(k.last_seq);
        // Reconcile with the client's held set (heals lost events older than the repeated window).
        let want: BTreeSet<u16> = k.held.iter().copied().collect();
        for vk in self.held.difference(&want).copied().collect::<Vec<_>>() {
            self.held.remove(&vk);
            out.push(Action::KeyUp(vk));
        }
        for vk in want.difference(&self.held).copied().collect::<Vec<_>>() {
            self.held.insert(vk);
            out.push(Action::KeyDown(vk));
        }
        out
    }

    pub fn release_all(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.held).into_iter().map(Action::KeyUp).collect()
    }
}

#[derive(Debug, Default)]
pub struct MouseTracker {
    last_seq: Option<u32>,
    buttons: u8,
}

impl MouseTracker {
    pub fn apply(&mut self, m: &MouseInput) -> Vec<Action> {
        let mut out = Vec::new();
        if self.last_seq.is_some_and(|l| !newer(m.seq, l)) {
            return out;
        }
        self.last_seq = Some(m.seq);
        if m.dx != 0 || m.dy != 0 {
            out.push(Action::Move(m.dx as i32, m.dy as i32));
        }
        for bit in [MOUSE_LEFT, MOUSE_RIGHT, MOUSE_MIDDLE, MOUSE_X1, MOUSE_X2] {
            let (was, now) = (self.buttons & bit != 0, m.buttons & bit != 0);
            if was != now {
                out.push(Action::Button(bit, now));
            }
        }
        self.buttons = m.buttons;
        if m.wheel != 0 {
            out.push(Action::Wheel(m.wheel as i32));
        }
        if m.hwheel != 0 {
            out.push(Action::HWheel(m.hwheel as i32));
        }
        out
    }

    pub fn release_all(&mut self) -> Vec<Action> {
        let out = [MOUSE_LEFT, MOUSE_RIGHT, MOUSE_MIDDLE, MOUSE_X1, MOUSE_X2]
            .into_iter()
            .filter(|b| self.buttons & b != 0)
            .map(|b| Action::Button(b, false))
            .collect();
        self.buttons = 0;
        out
    }
}

/// Per-session keyboard + mouse state; call [`DesktopInput::tick`] regularly.
#[derive(Debug, Default)]
pub struct DesktopInput {
    keys: KeyTracker,
    mouse: MouseTracker,
    last_rx: Option<Instant>,
    pub injected: u64,
    /// Keep the cursor inside this rectangle after moves (game sessions: the virtual display).
    pub clip: Option<veylith_display::Rect>,
    /// Newest INPUT_TEXT applied (clients send each text several times).
    last_text_seq: Option<u32>,
    /// Typing thread for INPUT_TEXT (started on first use).
    typer: Option<std::sync::mpsc::Sender<String>>,
}

/// Pause between typed characters. Many KEYEVENTF_UNICODE inputs in one burst arrive garbled in some
/// apps (measured: Windows 11 Notepad showed the first 6 characters, then the last character repeated),
/// so text is typed one character per SendInput call on its own thread (never delaying pad input).
const TYPE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(8);

fn typer_thread(rx: std::sync::mpsc::Receiver<String>) {
    while let Ok(text) = rx.recv() {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut i = 0;
        while i < units.len() {
            // A surrogate pair is one character: inject both halves together.
            let n = if (0xD800..0xDC00).contains(&units[i]) && i + 1 < units.len() { 2 } else { 1 };
            let a: Vec<Action> = units[i..i + n].iter().copied().map(Action::Char).collect();
            inject(&a);
            i += n;
            std::thread::sleep(TYPE_INTERVAL);
        }
    }
}

impl DesktopInput {
    pub fn mouse(&mut self, m: &MouseInput, now: Instant) {
        self.last_rx = Some(now);
        let a = self.mouse.apply(m);
        self.injected += inject(&a) as u64;
        if let Some(r) = self.clip.filter(|_| a.iter().any(|x| matches!(x, Action::Move(..)))) {
            clamp_cursor(r);
        }
    }

    pub fn keys(&mut self, k: &KeyInput, now: Instant) {
        self.last_rx = Some(now);
        let a = self.keys.apply(k);
        self.injected += inject(&a) as u64;
    }

    /// INPUT_TEXT: types `text` once per sequence number.
    pub fn text(&mut self, seq: u32, text: &str, now: Instant) {
        self.last_rx = Some(now);
        if self.last_text_seq.is_some_and(|last| !newer(seq, last)) {
            return;
        }
        self.last_text_seq = Some(seq);
        if self.typer.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            if std::thread::Builder::new().name("desktop-typer".into()).spawn(move || typer_thread(rx)).is_ok() {
                self.typer = Some(tx);
            }
        }
        if let Some(t) = &self.typer {
            let _ = t.send(text.to_string());
        }
    }

    pub fn tick(&mut self, now: Instant) {
        if self.last_rx.is_some_and(|t| now.duration_since(t) >= RELEASE_AFTER) {
            self.last_rx = None;
            let mut a = self.keys.release_all();
            a.extend(self.mouse.release_all());
            if !a.is_empty() {
                tracing::info!(n = a.len(), "desktop input silent; released keys/buttons");
                inject(&a);
            }
        }
    }
}

impl Drop for DesktopInput {
    fn drop(&mut self) {
        let mut a = self.keys.release_all();
        a.extend(self.mouse.release_all());
        inject(&a);
    }
}


/// Moves the cursor back inside `r` if it left it (relative moves can cross onto other monitors).
fn clamp_cursor(r: veylith_display::Rect) {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};
    let mut p = POINT::default();
    if unsafe { GetCursorPos(&mut p) }.is_err() {
        return;
    }
    let x = p.x.clamp(r.left, r.right - 1);
    let y = p.y.clamp(r.top, r.bottom - 1);
    if (x, y) != (p.x, p.y) {
        let _ = unsafe { SetCursorPos(x, y) };
    }
}

/// Performs `actions` with SendInput; returns how many inputs Windows accepted.
pub fn inject(actions: &[Action]) -> u32 {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    if actions.is_empty() {
        return 0;
    }
    // Microsoft Learn "KEYBDINPUT": with KEYEVENTF_UNICODE, wScan is a Unicode character and wVk must
    // be 0; the system synthesizes a VK_PACKET keystroke, so the text does not depend on the layout.
    let unicode = |unit: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: if up { KEYEVENTF_UNICODE | KEYEVENTF_KEYUP } else { KEYEVENTF_UNICODE },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs: Vec<INPUT> = actions
        .iter()
        .flat_map(|a| match *a {
            Action::Char(unit) => vec![unicode(unit, false), unicode(unit, true)],
            _ => vec![key_or_mouse(a)],
        })
        .collect();
    fn key_or_mouse(a: &Action) -> INPUT {
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        let mouse = |dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
        };
        match *a {
            Action::KeyDown(code) | Action::KeyUp(code) => {
                // Scan code input: Windows applies the PC's keyboard layout (KEYBDINPUT, KEYEVENTF_SCANCODE).
                let mut flags = KEYEVENTF_SCANCODE;
                if matches!(a, Action::KeyUp(_)) {
                    flags |= KEYEVENTF_KEYUP;
                }
                if code & veylith_protocol::KEY_EXTENDED != 0 {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: code & 0xFF, dwFlags: flags, time: 0, dwExtraInfo: 0 },
                    },
                }
            }
            Action::Move(dx, dy) => mouse(dx, dy, 0, MOUSEEVENTF_MOVE),
            Action::Button(b, down) => {
                let (flags, data) = match (b, down) {
                    (MOUSE_LEFT, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (MOUSE_LEFT, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (MOUSE_RIGHT, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (MOUSE_RIGHT, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (MOUSE_MIDDLE, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (MOUSE_MIDDLE, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (MOUSE_X1, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 0x0001 /* XBUTTON1, WinUser.h */),
                    (_, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 0x0002 /* XBUTTON2 */),
                };
                mouse(0, 0, data, flags)
            }
            Action::Wheel(v) => mouse(0, 0, v as u32, MOUSEEVENTF_WHEEL),
            Action::HWheel(v) => mouse(0, 0, v as u32, MOUSEEVENTF_HWHEEL),
            Action::Char(_) => unreachable!("typed above"),
        }
    }
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if (sent as usize) < inputs.len() {
        tracing::debug!(sent, total = inputs.len(), "SendInput did not inject everything (UIPI / secure desktop?)");
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use veylith_protocol::KeyEvent;

    fn k(last_seq: u32, events: &[(u16, bool)], held: &[u16]) -> KeyInput {
        KeyInput {
            last_seq,
            events: events.iter().map(|&(code, down)| KeyEvent { code, down }).collect(),
            held: held.to_vec(),
        }
    }

    #[test]
    fn repeated_events_apply_once() {
        let mut t = KeyTracker::default();
        assert_eq!(t.apply(&k(1, &[(0x41, true)], &[0x41])), vec![Action::KeyDown(0x41)]);
        // Next datagram repeats event 1 and adds event 2.
        assert_eq!(t.apply(&k(2, &[(0x41, true), (0x41, false)], &[])), vec![Action::KeyUp(0x41)]);
        // Exact duplicate: nothing.
        assert!(t.apply(&k(2, &[(0x41, true), (0x41, false)], &[])).is_empty());
    }

    #[test]
    fn lost_datagram_healed_by_history() {
        let mut t = KeyTracker::default();
        t.apply(&k(1, &[(0x10, true)], &[0x10])); // shift down
        // Datagram with seq 2 (A down) lost; seq 3 repeats 1..3.
        let a = t.apply(&k(3, &[(0x10, true), (0x41, true), (0x41, false)], &[0x10]));
        assert_eq!(a, vec![Action::KeyDown(0x41), Action::KeyUp(0x41)]);
    }

    #[test]
    fn held_set_releases_stuck_keys_and_stale_ignored() {
        let mut t = KeyTracker::default();
        t.apply(&k(5, &[(0x11, true)], &[0x11]));
        // Key-up and its repeats all lost; a keep-alive with an empty held set arrives.
        assert_eq!(t.apply(&k(9, &[], &[])), vec![Action::KeyUp(0x11)]);
        // An older, reordered datagram must not press it again.
        assert!(t.apply(&k(5, &[(0x11, true)], &[0x11])).is_empty());
    }

    #[test]
    fn mouse_buttons_and_order() {
        let mut m = MouseTracker::default();
        let a = m.apply(&MouseInput { seq: 1, dx: 3, dy: -2, buttons: MOUSE_LEFT, wheel: 120, hwheel: 0 });
        assert_eq!(a, vec![Action::Move(3, -2), Action::Button(MOUSE_LEFT, true), Action::Wheel(120)]);
        assert!(m.apply(&MouseInput { seq: 1, dx: 3, ..Default::default() }).is_empty()); // duplicate
        let a = m.apply(&MouseInput { seq: 2, buttons: 0, ..Default::default() });
        assert_eq!(a, vec![Action::Button(MOUSE_LEFT, false)]);
        m.apply(&MouseInput { seq: 3, buttons: MOUSE_RIGHT, ..Default::default() });
        assert_eq!(m.release_all(), vec![Action::Button(MOUSE_RIGHT, false)]);
    }

    #[test]
    fn sequence_wraps() {
        assert!(newer(1, u32::MAX));
        assert!(!newer(u32::MAX, 1));
    }
}
