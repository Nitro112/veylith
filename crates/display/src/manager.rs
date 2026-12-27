//! Lifecycle of one virtual display: snapshot → plug → identify → set mode →
//! (stream) → unplug → verify/restore layout.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::gdi::{self, DisplayInfo};
use crate::topology::{self, TopologySnapshot};
use crate::{BackendDisplayId, DisplayError, DisplayMode, Rect, Result, VirtualDisplayBackend};

const APPEAR_TIMEOUT: Duration = Duration::from_secs(10);
const DISAPPEAR_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);

/// Written before any display change, deleted after a clean teardown.
#[derive(Debug, Serialize, Deserialize)]
struct RecoveryRecord {
    pid: u32,
    backend: String,
    snapshot: TopologySnapshot,
}

pub struct DisplayManager {
    backend: Arc<dyn VirtualDisplayBackend>,
    recovery_path: PathBuf,
}

impl DisplayManager {
    pub fn new(backend: Arc<dyn VirtualDisplayBackend>, recovery_path: impl Into<PathBuf>) -> Self {
        Self {
            backend,
            recovery_path: recovery_path.into(),
        }
    }

    pub fn recovery_path(&self) -> &Path {
        &self.recovery_path
    }

    /// Call at host start-up. If a previous run crashed while a virtual
    /// display existed, restore the display layout it saved. Returns true if a
    /// recovery record was found.
    pub fn recover_if_needed(&self) -> Result<bool> {
        let Ok(text) = std::fs::read_to_string(&self.recovery_path) else {
            return Ok(false);
        };
        warn!(path = %self.recovery_path.display(), "found display recovery record from an unclean shutdown");
        match serde_json::from_str::<RecoveryRecord>(&text) {
            Ok(rec) if rec.pid != std::process::id() && process_alive(rec.pid) => {
                // Not a crash: another session is live. Never touch its displays.
                warn!(pid = rec.pid, "recovery record belongs to a running process; leaving it alone");
                return Ok(false);
            }
            Ok(rec) => {
                // Backends that remove their displays when the owner dies
                // (Parsec VDD) need a moment after the crash; give the
                // layout a chance to settle before comparing.
                std::thread::sleep(Duration::from_millis(500));
                match rec.snapshot.restore_if_changed() {
                    Ok(true) => info!("display layout restored after unclean shutdown"),
                    Ok(false) => info!("display layout already matches the saved layout"),
                    Err(e) => warn!("could not restore saved display layout: {e}"),
                }
            }
            Err(e) => warn!("ignoring unreadable recovery record: {e}"),
        }
        std::fs::remove_file(&self.recovery_path)?;
        Ok(true)
    }

    /// Creates a virtual display with the requested mode, placed to the right
    /// of the existing desktop so no physical monitor moves.
    pub fn create(&self, mode: DisplayMode) -> Result<VirtualDisplay> {
        let snapshot = topology::snapshot()?;
        self.write_recovery(&snapshot)?;

        let before: HashSet<String> = gdi::attached().into_iter().map(|d| d.gdi_name).collect();
        let id = self.backend.plug()?;

        // From here on the display must be unplugged on any error.
        let mut vd = VirtualDisplay {
            backend: Arc::clone(&self.backend),
            id,
            gdi_name: String::new(),
            mode,
            rect: Rect { left: 0, top: 0, right: 0, bottom: 0 },
            snapshot,
            recovery_path: self.recovery_path.clone(),
            released: false,
        };

        let info = self.wait_for_new_display(&before)?;
        vd.gdi_name = info.gdi_name.clone();
        info!(
            gdi_name = %info.gdi_name,
            monitor = ?info.monitor_device_id,
            attached = info.attached_to_desktop,
            mode = ?info.current_mode,
            "virtual display appeared"
        );
        let offered = gdi::supported_modes(&vd.gdi_name);
        debug!(modes = ?offered, "modes offered by virtual display");
        // A client may ask for its own panel size (e.g. a 3:2 laptop, 2160x1440) that the driver does
        // not offer: use the closest offered mode instead; the stream reports the size it really has.
        let mode = if offered.is_empty() || offered.contains(&mode) {
            mode
        } else {
            let chosen = closest_mode(&offered, mode);
            warn!(requested = %mode, %chosen, "requested mode is not offered by the virtual display; using the closest");
            chosen
        };
        vd.mode = mode;

        // Place it right of everything else, top-aligned with y = 0.
        let x = gdi::attached()
            .iter()
            .filter(|d| d.gdi_name != vd.gdi_name)
            .filter_map(|d| d.rect)
            .map(|r| r.right)
            .max()
            .unwrap_or(0);
        // Windows' display database may remember this monitor as detached
        // for the current monitor set (e.g. after a restore that ran while it
        // was plugged): activate its path explicitly.
        if !info.attached_to_desktop {
            if let Err(e) = topology::activate_display(&vd.gdi_name) {
                warn!("activating virtual display path failed: {e}");
            }
        }
        // Windows may still be attaching the new monitor (seen as
        // DISP_CHANGE_FAILED right after plug); retry briefly.
        let mut attempt = 0;
        loop {
            match gdi::set_mode_and_position(&vd.gdi_name, mode, x, 0) {
                Ok(()) => break,
                Err(e @ DisplayError::ModeChangeFailed { .. }) if attempt < 10 => {
                    attempt += 1;
                    debug!(attempt, "mode set not accepted yet: {e}; retrying");
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(e),
            }
        }

        let actual = gdi::current_mode(&vd.gdi_name);
        if actual != Some(mode) {
            warn!(requested = %mode, ?actual, "virtual display mode differs from request");
        }
        vd.rect = gdi::display_rect(&vd.gdi_name)
            .ok_or_else(|| DisplayError::Topology("virtual display not attached after mode set".into()))?;
        info!(gdi_name = %vd.gdi_name, %mode, rect = ?vd.rect, "virtual display ready");
        Ok(vd)
    }

    fn wait_for_new_display(&self, before: &HashSet<String>) -> Result<DisplayInfo> {
        let start = Instant::now();
        while start.elapsed() < APPEAR_TIMEOUT {
            let candidate = gdi::enumerate().into_iter().find(|d| {
                self.backend.owns_adapter(&d.adapter_description)
                    && d.monitor_device_id.is_some()
                    && !before.contains(&d.gdi_name)
            });
            if let Some(d) = candidate {
                // Give Windows a moment to attach it to the desktop itself;
                // if it doesn't, the mode set below attaches it.
                if d.attached_to_desktop || start.elapsed() > Duration::from_secs(2) {
                    return Ok(d);
                }
            }
            std::thread::sleep(POLL);
        }
        Err(DisplayError::DisplayDidNotAppear(APPEAR_TIMEOUT))
    }

    fn write_recovery(&self, snapshot: &TopologySnapshot) -> Result<()> {
        if let Some(dir) = self.recovery_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let rec = RecoveryRecord {
            pid: std::process::id(),
            backend: self.backend.name().to_owned(),
            snapshot: snapshot.clone(),
        };
        let tmp = self.recovery_path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&rec).expect("serializable"))?;
        std::fs::rename(&tmp, &self.recovery_path)?;
        Ok(())
    }
}

/// A live virtual display. Dropping it releases the display; prefer
/// [`release`](Self::release) to observe errors.
pub struct VirtualDisplay {
    backend: Arc<dyn VirtualDisplayBackend>,
    id: BackendDisplayId,
    gdi_name: String,
    mode: DisplayMode,
    rect: Rect,
    snapshot: TopologySnapshot,
    recovery_path: PathBuf,
    released: bool,
}

impl VirtualDisplay {
    /// GDI device name, e.g. `\\.\DISPLAY9`. Also the DXGI output name.
    pub fn gdi_name(&self) -> &str {
        &self.gdi_name
    }
    pub fn mode(&self) -> DisplayMode {
        self.mode
    }
    /// Desktop rectangle of the virtual display.
    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// Unplugs the display, waits until Windows removed it, and verifies (and
    /// if needed restores) the original layout.
    pub fn release(mut self) -> Result<()> {
        self.release_inner()
    }

    fn release_inner(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        self.backend.unplug(self.id)?;

        if !self.gdi_name.is_empty() {
            let start = Instant::now();
            while gdi::display_rect(&self.gdi_name).is_some() {
                if start.elapsed() > DISAPPEAR_TIMEOUT {
                    warn!(gdi_name = %self.gdi_name, "virtual display still attached after unplug");
                    break;
                }
                std::thread::sleep(POLL);
            }
        }
        // Windows applies layout changes asynchronously; allow a short settle.
        // Displays of the backend's adapter are ignored: ours is gone, and
        // others belong to other sessions/apps and must not be "restored away".
        let backend = Arc::clone(&self.backend);
        let ignore = move |adapter: &str| backend.owns_adapter(adapter);
        let start = Instant::now();
        while !self.snapshot.matches_current_except(&ignore) && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(POLL);
        }
        let restored = self.snapshot.restore_if_changed_except(&ignore)?;
        if !restored {
            info!("display layout matches pre-session layout");
        }
        let _ = std::fs::remove_file(&self.recovery_path);
        Ok(())
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        if let Err(e) = self.release_inner() {
            warn!("releasing virtual display failed: {e}");
        }
    }
}

/// True if a process with this id exists (exit code still pending).
fn process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        ok && code == STILL_ACTIVE.0 as u32
    }
}

/// The offered mode to use for `want`: same refresh rate if offered (else the highest not above it,
/// else the lowest), then the largest size that fits within `want` (ties: closest aspect ratio);
/// if nothing fits, the smallest offered size.
pub fn closest_mode(offered: &[DisplayMode], want: DisplayMode) -> DisplayMode {
    let rates: Vec<u32> = offered.iter().map(|m| m.refresh_hz).collect();
    let hz = if rates.contains(&want.refresh_hz) {
        want.refresh_hz
    } else {
        rates.iter().copied().filter(|&r| r <= want.refresh_hz).max().or_else(|| rates.iter().copied().min()).unwrap_or(want.refresh_hz)
    };
    let same_rate: Vec<DisplayMode> = offered.iter().copied().filter(|m| m.refresh_hz == hz).collect();
    let aspect = |m: &DisplayMode| ((m.width as f64 / m.height as f64) - (want.width as f64 / want.height as f64)).abs();
    let fits = same_rate.iter().filter(|m| m.width <= want.width && m.height <= want.height);
    let best = fits.max_by(|a, b| {
        let (aa, ab) = (a.width as u64 * a.height as u64, b.width as u64 * b.height as u64);
        aa.cmp(&ab).then(aspect(b).total_cmp(&aspect(a)))
    });
    match best {
        Some(m) => *m,
        None => same_rate.iter().copied().min_by_key(|m| m.width as u64 * m.height as u64).unwrap_or(want),
    }
}

#[cfg(test)]
mod closest_mode_tests {
    use super::*;

    fn m(width: u32, height: u32, refresh_hz: u32) -> DisplayMode {
        DisplayMode { width, height, refresh_hz }
    }

    #[test]
    fn picks_largest_fitting_mode_at_same_rate() {
        let offered = [m(1280, 720, 60), m(1920, 1080, 60), m(1920, 1080, 144), m(1920, 1200, 60), m(2560, 1440, 60), m(1600, 1200, 60)];
        assert_eq!(closest_mode(&offered, m(2160, 1440, 60)), m(1920, 1200, 60));
        assert_eq!(closest_mode(&offered, m(1920, 1080, 120)), m(1920, 1080, 60));
        assert_eq!(closest_mode(&offered, m(1024, 600, 60)), m(1280, 720, 60));
        assert_eq!(closest_mode(&offered, m(1920, 1080, 144)), m(1920, 1080, 144));
    }
}
