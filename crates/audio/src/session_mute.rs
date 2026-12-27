//! Mutes a process tree's audio sessions on the PC's default render device
//! while it is streamed (IMMDeviceEnumerator → IAudioSessionManager2 →
//! IAudioSessionControl2::GetProcessId → ISimpleAudioVolume::SetMute; all
//! documented Core Audio APIs). Windows remembers per-app mute, so the
//! previous state is restored on drop.
//!
//! It can also set the sessions' volume (`ISimpleAudioVolume::SetMasterVolume`, the app's slider in the
//! Windows volume mixer): process loopback captures the game *after* that slider, so a game left at 50 %
//! on the PC streamed at half level (measured). The previous volume is restored on
//! drop too. The per-app mute also silences the capture (measured), so the
//! TV-only route uses [`EndpointMute`] (the PC's output device) for silence on the PC instead.

use windows::Win32::Media::Audio::{
    IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
    eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::core::Interface;

/// Sessions muted by us, with their previous mute state.
pub struct SessionMute {
    /// (session instance id, volume control, mute state before us, volume before us if we changed it)
    muted: Vec<(String, ISimpleAudioVolume, bool, Option<f32>)>,
    /// Mute the sessions (false: only set the volume).
    mute: bool,
    /// Volume to set on the sessions (0.0–1.0); None leaves it.
    volume: Option<f32>,
}

// COM objects are used from the MTA only.
unsafe impl Send for SessionMute {}

fn sessions() -> windows::core::Result<Vec<(u32, String, ISimpleAudioVolume)>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None)?;
        let list = mgr.GetSessionEnumerator()?;
        let mut out = Vec::new();
        for i in 0..list.GetCount()? {
            let ctl = list.GetSession(i)?;
            let ctl2: IAudioSessionControl2 = ctl.cast()?;
            let pid = ctl2.GetProcessId().unwrap_or(0);
            if pid != 0 {
                let id = ctl2.GetSessionInstanceIdentifier()?;
                let id_s = id.to_string().unwrap_or_default();
                windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as _));
                out.push((pid, id_s, ctl.cast::<ISimpleAudioVolume>()?));
            }
        }
        Ok(out)
    }
}

/// The default render device's master volume (0.0–1.0 scalar, dB) and mute (read only).
/// `IAudioEndpointVolume::GetMasterVolumeLevelScalar` / `GetMasterVolumeLevel` / `GetMute`.
pub fn endpoint_volume() -> windows::core::Result<(f32, f32, bool)> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let ep: IAudioEndpointVolume = en.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
        Ok((ep.GetMasterVolumeLevelScalar()?, ep.GetMasterVolumeLevel()?, ep.GetMute()?.as_bool()))
    }
}

/// Sets the default render device's master volume (scalar 0.0–1.0); returns the previous scalar.
/// `IAudioEndpointVolume::SetMasterVolumeLevelScalar` (for tests; the caller restores it).
pub fn set_endpoint_volume(scalar: f32) -> windows::core::Result<f32> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let ep: IAudioEndpointVolume = en.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
        let prev = ep.GetMasterVolumeLevelScalar()?;
        ep.SetMasterVolumeLevelScalar(scalar.clamp(0.0, 1.0), std::ptr::null())?;
        Ok(prev)
    }
}

/// Sets the default render device's mute (`IAudioEndpointVolume::SetMute`); returns the previous state.
pub fn set_endpoint_mute(mute: bool) -> windows::core::Result<bool> {
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let ep: IAudioEndpointVolume = en.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
        let prev = ep.GetMute()?.as_bool();
        ep.SetMute(mute, std::ptr::null())?;
        Ok(prev)
    }
}

impl SessionMute {
    /// Mutes, volume unchanged.
    pub fn new() -> Self {
        Self { muted: Vec::new(), mute: true, volume: None }
    }

    /// Mutes (if `mute`) and sets the volume to `volume` (if given), e.g. `(true, Some(1.0))` while a game
    /// streams only to the client: silent on the PC, captured at full level whatever its mixer slider says.
    pub fn with(mute: bool, volume: Option<f32>) -> Self {
        Self { muted: Vec::new(), mute, volume: volume.map(|v| v.clamp(0.0, 1.0)) }
    }

    /// Mutes every session whose process is in `pids` (call periodically:
    /// games open sessions late). Returns how many were newly muted.
    pub fn mute_pids(&mut self, pids: &[u32]) -> usize {
        let Ok(all) = sessions() else { return 0 };
        let mut n = 0;
        for (pid, id, vol) in all {
            if !pids.contains(&pid) || self.muted.iter().any(|(m, ..)| m == &id) {
                continue;
            }
            unsafe {
                let was = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                let muted = !self.mute || vol.SetMute(true, std::ptr::null()).is_ok();
                let prev = self.volume.and_then(|v| {
                    let prev = vol.GetMasterVolume().ok()?;
                    vol.SetMasterVolume(v, std::ptr::null()).ok().map(|_| prev)
                });
                if muted || prev.is_some() {
                    self.muted.push((id, vol, was, prev));
                    n += 1;
                }
            }
        }
        n
    }

    /// Mutes every session except those of `keep` (the whole PC's sound, for Desktop streaming).
    /// Call periodically. Returns how many were newly muted.
    pub fn mute_all_except(&mut self, keep: u32) -> usize {
        let Ok(all) = sessions() else { return 0 };
        let pids: Vec<u32> = all.iter().map(|(p, ..)| *p).filter(|p| *p != keep).collect();
        self.mute_pids(&pids)
    }

    /// Sets the mute flag of every session of `pids` (no restore; for tests and repairs).
    /// Returns how many sessions were changed.
    pub fn set_mute_pids(pids: &[u32], mute: bool) -> usize {
        let Ok(all) = sessions() else { return 0 };
        all.iter().filter(|(pid, ..)| pids.contains(pid)).filter(|(.., v)| unsafe { v.SetMute(mute, std::ptr::null()).is_ok() }).count()
    }

    pub fn restore(&mut self) {
        for (_, vol, was, prev) in self.muted.drain(..) {
            unsafe {
                if let Some(v) = prev {
                    let _ = vol.SetMasterVolume(v, std::ptr::null());
                }
                if self.mute {
                    let _ = vol.SetMute(was, std::ptr::null());
                }
            }
        }
    }
}

impl Default for SessionMute {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for SessionMute {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Mutes the PC's output device (the default render endpoint; also a new default chosen mid-session) while a
/// session plays only on the client. Unlike a per-app mute (which silences the process-loopback capture too,
/// measured), the endpoint mute comes after the loopback tap: a tone captured at -53.3 dBFS
/// both with the endpoint muted and unmuted (`audio-test --endpoint-mute`). Previous mute states are restored
/// on drop. `marker` (a file) lists the devices we muted so that a host that crashed can unmute them at its
/// next start ([`EndpointMute::recover`]).
pub struct EndpointMute {
    /// (device id, endpoint volume, mute state before us)
    muted: Vec<(String, windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume, bool)>,
    marker: std::path::PathBuf,
}

// COM objects are used from the MTA only.
unsafe impl Send for EndpointMute {}

fn default_endpoint() -> windows::core::Result<(String, windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume)> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = dev.GetId()?;
        let id_s = id.to_string().unwrap_or_default();
        windows::Win32::System::Com::CoTaskMemFree(Some(id.0 as _));
        Ok((id_s, dev.Activate(CLSCTX_ALL, None)?))
    }
}

impl EndpointMute {
    pub fn new(marker: impl Into<std::path::PathBuf>) -> Self {
        Self { muted: Vec::new(), marker: marker.into() }
    }

    /// Mutes the current default output device if not done yet. Call periodically. True if it muted one now.
    pub fn maintain(&mut self) -> bool {
        let Ok((id, ep)) = default_endpoint() else { return false };
        if self.muted.iter().any(|(m, ..)| m == &id) {
            return false;
        }
        unsafe {
            let was = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            if ep.SetMute(true, std::ptr::null()).is_err() {
                return false;
            }
            self.muted.push((id, ep, was));
        }
        let ids: Vec<&str> = self.muted.iter().filter(|(.., was)| !was).map(|(id, ..)| id.as_str()).collect();
        let _ = std::fs::write(&self.marker, ids.join("\n"));
        true
    }

    /// Unmutes the devices listed in `marker` (left by a host that ended without restoring) and deletes it.
    pub fn recover(marker: &std::path::Path) -> usize {
        let Ok(text) = std::fs::read_to_string(marker) else { return 0 };
        let mut n = 0;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                for id in text.lines().filter(|l| !l.trim().is_empty()) {
                    let wid: Vec<u16> = id.trim().encode_utf16().chain(Some(0)).collect();
                    if let Ok(dev) = en.GetDevice(windows::core::PCWSTR(wid.as_ptr())) {
                        if let Ok(ep) = dev.Activate::<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume>(CLSCTX_ALL, None) {
                            if ep.SetMute(false, std::ptr::null()).is_ok() {
                                n += 1;
                            }
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_file(marker);
        n
    }

    pub fn restore(&mut self) {
        for (_, ep, was) in self.muted.drain(..) {
            unsafe {
                let _ = ep.SetMute(was, std::ptr::null());
            }
        }
        let _ = std::fs::remove_file(&self.marker);
    }
}

impl Drop for EndpointMute {
    fn drop(&mut self) {
        self.restore();
    }
}
