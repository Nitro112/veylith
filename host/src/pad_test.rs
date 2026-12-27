//! `veylith-host pad-test`: plugs a ViGEm virtual Xbox 360 pad through the same
//! PadManager the stream uses, drives a sequence of states and verifies each
//! via XInput readback. `veylith-host xinput` prints all XInput slots.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use veylith_input::PadManager;
use veylith_input::vigem::ViGEmBackend;
use veylith_protocol::GamepadState;
use windows::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};

pub fn read_xinput(user: u32) -> Option<XINPUT_STATE> {
    let mut st = XINPUT_STATE::default();
    (unsafe { XInputGetState(user, &mut st) } == 0).then_some(st)
}

pub fn print_xinput() {
    for u in 0..4 {
        match read_xinput(u) {
            Some(s) => {
                let g = s.Gamepad;
                println!(
                    "XInput {u}: packet {} buttons {:#06x} LT {} RT {} L ({}, {}) R ({}, {})",
                    s.dwPacketNumber, g.wButtons.0, g.bLeftTrigger, g.bRightTrigger, g.sThumbLX, g.sThumbLY, g.sThumbRX, g.sThumbRY
                );
            }
            None => println!("XInput {u}: not connected"),
        }
    }
}

pub fn run() -> Result<()> {
    let mut pads = PadManager::new(Box::new(ViGEmBackend::new()?));
    let steps = [
        GamepadState::default(),                                                        // neutral first (plug state)
        GamepadState { buttons: 0x1000, ..Default::default() },                         // A
        GamepadState { buttons: 0x8000 | 0x0001, left_trigger: 200, ..Default::default() }, // Y + up, LT
        GamepadState { lx: -32768, ly: 32767, rx: 12345, ry: -12345, right_trigger: 255, ..Default::default() },
        GamepadState::default(),
    ];
    let mut user = None;
    let mut failures = 0;
    for (i, step) in steps.iter().enumerate() {
        let st = GamepadState { pad: 0, connected: true, seq: i as u32 + 1, ..*step };
        pads.apply(&st, Instant::now())?;
        if user.is_none() {
            user = pads.user_index(0);
            println!("virtual pad is XInput user {user:?}");
        }
        let u = user.context("virtual pad has no XInput user index")?;
        std::thread::sleep(Duration::from_millis(30));
        let g = read_xinput(u).context("XInput reports the virtual pad as disconnected")?.Gamepad;
        let got = (g.wButtons.0, g.bLeftTrigger, g.bRightTrigger, g.sThumbLX, g.sThumbLY, g.sThumbRX, g.sThumbRY);
        let want = (st.buttons, st.left_trigger, st.right_trigger, st.lx, st.ly, st.rx, st.ry);
        let ok = got == want;
        failures += !ok as u32;
        println!("[{}] step {i}: sent {want:?} read {got:?}", if ok { "PASS" } else { "FAIL" });
    }
    // Latency: apply → visible through XInput (what a game polling XInput
    // sees), 200 alternating states, busy-polling readback.
    {
        let u = user.unwrap();
        let mut lat_us: Vec<u64> = Vec::new();
        for k in 0..200u32 {
            let rx: i16 = if k % 2 == 0 { 20000 } else { -20000 };
            let st = GamepadState { pad: 0, connected: true, seq: 1000 + k, rx, ..Default::default() };
            let t0 = Instant::now();
            pads.apply(&st, t0)?;
            loop {
                if read_xinput(u).is_some_and(|s| s.Gamepad.sThumbRX == rx) {
                    lat_us.push(t0.elapsed().as_micros() as u64);
                    break;
                }
                if t0.elapsed() > Duration::from_millis(100) {
                    println!("[FAIL] state {k} not visible within 100 ms");
                    failures += 1;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        lat_us.sort_unstable();
        if !lat_us.is_empty() {
            let p = |q: f64| lat_us[((lat_us.len() - 1) as f64 * q) as usize];
            println!(
                "[INFO] apply→XInput latency over {} updates: p50 {} us, p99 {} us, max {} us",
                lat_us.len(),
                p(0.5),
                p(0.99),
                lat_us.last().unwrap()
            );
        }
    }
    // Timeout neutralisation.
    pads.apply(&GamepadState { pad: 0, connected: true, seq: 5000, buttons: 0x2000, ..Default::default() }, Instant::now())?;
    std::thread::sleep(Duration::from_millis(600));
    pads.tick(Instant::now());
    std::thread::sleep(Duration::from_millis(30));
    let b = read_xinput(user.unwrap()).map(|s| s.Gamepad.wButtons.0);
    let ok = b == Some(0);
    failures += !ok as u32;
    println!("[{}] held B released after 600 ms without packets (buttons now {b:?})", if ok { "PASS" } else { "FAIL" });

    let u = user.unwrap();
    pads.apply(&GamepadState { pad: 0, connected: false, seq: 5001, ..Default::default() }, Instant::now())?;
    std::thread::sleep(Duration::from_millis(300));
    let gone = read_xinput(u).is_none();
    failures += !gone as u32;
    println!("[{}] virtual pad unplugged (XInput user {u} disconnected: {gone})", if gone { "PASS" } else { "FAIL" });
    if failures > 0 {
        bail!("{failures} pad checks failed");
    }
    println!("=== ALL PAD CHECKS PASSED ===");
    Ok(())
}
