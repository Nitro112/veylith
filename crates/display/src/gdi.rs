//! Driver-independent display enumeration and mode setting through the
//! documented GDI display APIs (`EnumDisplayDevicesW`, `EnumDisplaySettingsExW`,
//! `ChangeDisplaySettingsExW`).

use serde::{Deserialize, Serialize};
use windows::Win32::Graphics::Gdi::{
    CDS_TYPE, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_FLAGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayDevicesW,
    EnumDisplaySettingsExW,
};
use windows::core::PCWSTR;

use crate::wide::{from_wide, to_wide};
use crate::{DisplayError, DisplayMode, Rect, Result};

/// One Windows display source (`\\.\DISPLAYn`) and the monitor attached to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// GDI device name, e.g. `\\.\DISPLAY5`.
    pub gdi_name: String,
    /// Adapter description, e.g. `AMD Radeon RX 6900 XT`.
    pub adapter_description: String,
    /// Monitor friendly name, if a monitor is connected to this source.
    pub monitor_name: Option<String>,
    /// Monitor device id, e.g. `MONITOR\PSCCDD0\{...}\0004`.
    pub monitor_device_id: Option<String>,
    pub attached_to_desktop: bool,
    pub primary: bool,
    /// Desktop rectangle, if attached.
    pub rect: Option<Rect>,
    pub current_mode: Option<DisplayMode>,
}

fn display_device() -> DISPLAY_DEVICEW {
    DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    }
}

fn devmode() -> DEVMODEW {
    DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    }
}

/// Enumerates every display source Windows knows about.
pub fn enumerate() -> Vec<DisplayInfo> {
    let mut out = Vec::new();
    let mut i = 0u32;
    loop {
        let mut dd = display_device();
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dd, 0) }.as_bool() {
            break;
        }
        i += 1;
        let gdi_name = from_wide(&dd.DeviceName);
        let attached = dd.StateFlags.contains(DISPLAY_DEVICE_ATTACHED_TO_DESKTOP);

        let name_w = to_wide(&gdi_name);
        let mut mon = display_device();
        let has_monitor =
            unsafe { EnumDisplayDevicesW(PCWSTR(name_w.as_ptr()), 0, &mut mon, 0) }.as_bool();

        let (rect, current_mode) = if attached {
            match current_devmode(&gdi_name) {
                Some(dm) => (Some(devmode_rect(&dm)), Some(devmode_mode(&dm))),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        out.push(DisplayInfo {
            adapter_description: from_wide(&dd.DeviceString),
            monitor_name: has_monitor.then(|| from_wide(&mon.DeviceString)),
            monitor_device_id: has_monitor.then(|| from_wide(&mon.DeviceID)),
            attached_to_desktop: attached,
            primary: dd.StateFlags.contains(DISPLAY_DEVICE_PRIMARY_DEVICE),
            rect,
            current_mode,
            gdi_name,
        });
    }
    out
}

/// Displays currently attached to the desktop.
pub fn attached() -> Vec<DisplayInfo> {
    enumerate()
        .into_iter()
        .filter(|d| d.attached_to_desktop)
        .collect()
}

fn current_devmode(gdi_name: &str) -> Option<DEVMODEW> {
    let name_w = to_wide(gdi_name);
    let mut dm = devmode();
    unsafe {
        EnumDisplaySettingsExW(
            PCWSTR(name_w.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
            ENUM_DISPLAY_SETTINGS_FLAGS(0),
        )
    }
    .as_bool()
    .then_some(dm)
}

fn devmode_mode(dm: &DEVMODEW) -> DisplayMode {
    DisplayMode {
        width: dm.dmPelsWidth,
        height: dm.dmPelsHeight,
        refresh_hz: dm.dmDisplayFrequency,
    }
}

fn devmode_rect(dm: &DEVMODEW) -> Rect {
    // SAFETY: for display devices the position lives in the display variant
    // of the union; it is plain-old-data either way.
    let pos = unsafe { dm.Anonymous1.Anonymous2.dmPosition };
    Rect {
        left: pos.x,
        top: pos.y,
        right: pos.x + dm.dmPelsWidth as i32,
        bottom: pos.y + dm.dmPelsHeight as i32,
    }
}

/// Current mode of a display, if it is attached.
pub fn current_mode(gdi_name: &str) -> Option<DisplayMode> {
    current_devmode(gdi_name).map(|dm| devmode_mode(&dm))
}

/// Current desktop rectangle of a display, if it is attached.
pub fn display_rect(gdi_name: &str) -> Option<Rect> {
    current_devmode(gdi_name).map(|dm| devmode_rect(&dm))
}

/// All modes the driver offers for a display (deduplicated, sorted).
pub fn supported_modes(gdi_name: &str) -> Vec<DisplayMode> {
    let name_w = to_wide(gdi_name);
    let mut modes = Vec::new();
    let mut i = 0u32;
    loop {
        let mut dm = devmode();
        let ok = unsafe {
            EnumDisplaySettingsExW(
                PCWSTR(name_w.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(i),
                &mut dm,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        }
        .as_bool();
        if !ok {
            break;
        }
        i += 1;
        modes.push(devmode_mode(&dm));
    }
    modes.sort_by_key(|m| (m.width, m.height, m.refresh_hz));
    modes.dedup();
    modes
}

/// Applies a mode and desktop position to a display. Attaches the display to
/// the desktop if it was not attached. Only the given display is touched.
pub fn set_mode_and_position(gdi_name: &str, mode: DisplayMode, x: i32, y: i32) -> Result<()> {
    if !supported_modes(gdi_name).contains(&mode) {
        return Err(DisplayError::ModeUnsupported {
            device: gdi_name.to_owned(),
            mode,
        });
    }
    let name_w = to_wide(gdi_name);
    let mut dm = devmode();
    dm.dmPelsWidth = mode.width;
    dm.dmPelsHeight = mode.height;
    dm.dmDisplayFrequency = mode.refresh_hz;
    dm.Anonymous1.Anonymous2.dmPosition.x = x;
    dm.Anonymous1.Anonymous2.dmPosition.y = y;
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_POSITION;

    let code = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(name_w.as_ptr()),
            Some(&dm),
            None,
            CDS_TYPE(CDS_UPDATEREGISTRY.0),
            None,
        )
    };
    if code != DISP_CHANGE_SUCCESSFUL {
        return Err(DisplayError::ModeChangeFailed {
            device: gdi_name.to_owned(),
            code: code.0,
        });
    }
    Ok(())
}
