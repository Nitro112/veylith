//! ViGEmBus backend (virtual Xbox 360 controller) through the pure-Rust,
//! MIT-licensed `vigem-client` crate. ViGEmBus must already be installed;
//! this crate never installs drivers. ViGEmBus is retired upstream.

use tracing::info;
use vigem_client::{Client, TargetId, XButtons, XGamepad, Xbox360Wired};

use crate::{InputError, PadReport, Result, VirtualPad, VirtualPadBackend};

pub struct ViGEmBackend;

impl ViGEmBackend {
    /// Checks that the bus driver is reachable.
    pub fn new() -> Result<Self> {
        Client::connect().map_err(|e| InputError::Unavailable(format!("ViGEmBus not reachable: {e:?}")))?;
        info!("ViGEmBus reachable");
        Ok(Self)
    }
}

struct ViGEmPad {
    target: Xbox360Wired<Client>,
    /// Latest motor request from the game, written by the notification thread.
    rumble: std::sync::Arc<std::sync::Mutex<Option<(u8, u8)>>>,
    notify: Option<std::thread::JoinHandle<()>>,
}

impl VirtualPad for ViGEmPad {
    fn update(&mut self, r: &PadReport) -> Result<()> {
        let g = XGamepad {
            buttons: XButtons(r.buttons),
            left_trigger: r.left_trigger,
            right_trigger: r.right_trigger,
            thumb_lx: r.lx,
            thumb_ly: r.ly,
            thumb_rx: r.rx,
            thumb_ry: r.ry,
        };
        self.target.update(&g).map_err(|e| InputError::Backend(format!("update: {e:?}")))
    }

    fn user_index(&mut self) -> Option<u32> {
        self.target.get_user_index().ok()
    }

    fn take_rumble(&mut self) -> Option<(u8, u8)> {
        self.rumble.lock().unwrap().take()
    }
}

impl Drop for ViGEmPad {
    fn drop(&mut self) {
        let _ = self.target.unplug();
        // Unplugging aborts the pending notification request, which ends the thread.
        if let Some(t) = self.notify.take() {
            let _ = t.join();
        }
    }
}

impl VirtualPadBackend for ViGEmBackend {
    fn name(&self) -> &str {
        "vigem-x360"
    }

    fn plug(&mut self) -> Result<Box<dyn VirtualPad>> {
        let client = Client::connect().map_err(|e| InputError::Unavailable(format!("{e:?}")))?;
        let mut target = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
        target.plugin().map_err(|e| InputError::Backend(format!("plugin: {e:?}")))?;
        target.wait_ready().map_err(|e| InputError::Backend(format!("wait_ready: {e:?}")))?;
        // Observed 2026-12-17 (ViGEmBus 1.21.442): a fresh pad reports
        // non-zero sticks through XInput until its first *changed* report; a
        // neutral first report is not enough. Nudge then centre so games
        // never see phantom stick input at connect.
        // Rumble: XInputSetState from the game reaches us as XUSB notifications (vigem-client
        // XRequestNotification; motor values are the high bytes of XInput's u16 speeds).
        let rumble = std::sync::Arc::new(std::sync::Mutex::new(None));
        let notify = match target.request_notification() {
            Ok(req) => {
                let r = std::sync::Arc::clone(&rumble);
                Some(req.spawn_thread(move |_, n| *r.lock().unwrap() = Some((n.large_motor, n.small_motor))))
            }
            Err(e) => {
                tracing::warn!("rumble notifications unavailable: {e:?}");
                None
            }
        };
        let mut pad = ViGEmPad { target, rumble, notify };
        // The first report(s) can fail with ERROR_NO_MORE_ITEMS (259) for a
        // few ms after plug-in even though wait_ready returned; retry the
        // nudge until accepted, then centre.
        let start = std::time::Instant::now();
        loop {
            match pad.update(&PadReport { lx: 1, ..Default::default() }) {
                Ok(()) => break,
                Err(e) if start.elapsed() < std::time::Duration::from_secs(1) => {
                    tracing::debug!("virtual pad not ready yet: {e}");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
        pad.update(&PadReport::default())?;
        tracing::debug!(ready_ms = start.elapsed().as_millis() as u64, "virtual pad initialised to neutral");
        Ok(Box::new(pad))
    }
}
