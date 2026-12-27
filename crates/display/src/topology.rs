//! Snapshot and restore of the Windows display configuration through the
//! Connecting and Configuring Displays (CCD) API.
//!
//! A snapshot is taken before a virtual display is created and persisted to a
//! recovery file. If the host exits normally the file is deleted after the
//! layout has been verified. If the host crashes, the next start finds the file
//! and restores the layout if it differs.

use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY,
    SDC_SAVE_TO_DATABASE, SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};

use crate::gdi;
use crate::{DisplayError, Rect, Result};

/// What the user sees: which displays are on the desktop, where, and which is
/// primary. Used to decide whether a restore is needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutEntry {
    pub gdi_name: String,
    pub rect: Option<Rect>,
    pub primary: bool,
    /// Adapter description; used to ignore virtual displays of the backend
    /// (ours or another session's) when comparing layouts.
    #[serde(default)]
    pub adapter: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopologySnapshot {
    pub layout: Vec<LayoutEntry>,
    /// Raw `DISPLAYCONFIG_PATH_INFO` array, hex encoded.
    paths_hex: String,
    /// Raw `DISPLAYCONFIG_MODE_INFO` array, hex encoded.
    modes_hex: String,
}

/// Current desktop layout, sorted by GDI name.
pub fn current_layout() -> Vec<LayoutEntry> {
    let mut v: Vec<LayoutEntry> = gdi::attached()
        .into_iter()
        .map(|d| LayoutEntry {
            gdi_name: d.gdi_name,
            rect: d.rect,
            primary: d.primary,
            adapter: d.adapter_description,
        })
        .collect();
    v.sort_by(|a, b| a.gdi_name.cmp(&b.gdi_name));
    v
}

/// Captures the active display configuration.
pub fn snapshot() -> Result<TopologySnapshot> {
    let (paths, modes) = query_active()?;
    Ok(TopologySnapshot {
        layout: current_layout(),
        paths_hex: to_hex(as_bytes(&paths)),
        modes_hex: to_hex(as_bytes(&modes)),
    })
}

impl TopologySnapshot {
    /// True if the current desktop layout equals the snapshot, ignoring
    /// displays whose adapter `ignore` returns true for (virtual displays
    /// that other sessions or apps may legitimately have plugged in).
    pub fn matches_current_except(&self, ignore: &dyn Fn(&str) -> bool) -> bool {
        let keep = |v: Vec<LayoutEntry>| -> Vec<LayoutEntry> { v.into_iter().filter(|e| !ignore(&e.adapter)).collect() };
        keep(current_layout()) == keep(self.layout.clone())
    }

    /// True if the current desktop layout equals the snapshot.
    pub fn matches_current(&self) -> bool {
        self.matches_current_except(&|_| false)
    }

    /// Re-applies the snapshot's display configuration.
    pub fn restore(&self) -> Result<()> {
        let paths: Vec<DISPLAYCONFIG_PATH_INFO> = from_bytes(&from_hex(&self.paths_hex)?)?;
        let modes: Vec<DISPLAYCONFIG_MODE_INFO> = from_bytes(&from_hex(&self.modes_hex)?)?;
        let rc = unsafe {
            SetDisplayConfig(
                Some(&paths),
                Some(&modes),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
            )
        };
        if rc != ERROR_SUCCESS.0 as i32 {
            return Err(DisplayError::Topology(format!("SetDisplayConfig returned {rc}")));
        }
        info!("display configuration restored from snapshot");
        Ok(())
    }

    /// Restores only if the layout of non-ignored displays differs.
    /// Returns whether a restore was done.
    pub fn restore_if_changed_except(&self, ignore: &dyn Fn(&str) -> bool) -> Result<bool> {
        if self.matches_current_except(ignore) {
            return Ok(false);
        }
        warn!(
            expected = ?self.layout,
            actual = ?current_layout(),
            "display layout differs from snapshot; restoring"
        );
        self.restore()?;
        Ok(true)
    }

    pub fn restore_if_changed(&self) -> Result<bool> {
        self.restore_if_changed_except(&|_| false)
    }
}

fn query_active() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    for _ in 0..5 {
        let mut npaths = 0u32;
        let mut nmodes = 0u32;
        let rc = unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut npaths, &mut nmodes) };
        if rc != ERROR_SUCCESS {
            return Err(DisplayError::Topology(format!("GetDisplayConfigBufferSizes: {rc:?}")));
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); npaths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nmodes as usize];
        let rc = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut npaths,
                paths.as_mut_ptr(),
                &mut nmodes,
                modes.as_mut_ptr(),
                None,
            )
        };
        if rc == ERROR_INSUFFICIENT_BUFFER {
            continue; // topology changed between the two calls
        }
        if rc != ERROR_SUCCESS {
            return Err(DisplayError::Topology(format!("QueryDisplayConfig: {rc:?}")));
        }
        paths.truncate(npaths as usize);
        modes.truncate(nmodes as usize);
        return Ok((paths, modes));
    }
    Err(DisplayError::Topology("display configuration kept changing".into()))
}

fn as_bytes<T: Copy>(v: &[T]) -> &[u8] {
    // SAFETY: the CCD structs are plain-old-data `repr(C)` types.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) }
}

fn from_bytes<T: Copy + Default>(bytes: &[u8]) -> Result<Vec<T>> {
    let size = size_of::<T>();
    if bytes.len() % size != 0 {
        return Err(DisplayError::Topology("corrupt snapshot".into()));
    }
    let mut v = vec![T::default(); bytes.len() / size];
    // SAFETY: lengths match and T is plain-old-data.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), v.as_mut_ptr() as *mut u8, bytes.len());
    }
    Ok(v)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(s: &str) -> Result<Vec<u8>> {
    if s.len() % 2 != 0 {
        return Err(DisplayError::Topology("corrupt snapshot hex".into()));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|_| DisplayError::Topology("corrupt snapshot hex".into()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let data = [0u8, 1, 0x7f, 0x80, 0xff];
        assert_eq!(from_hex(&to_hex(&data)).unwrap(), data);
    }

    #[test]
    fn pod_roundtrip() {
        let v = vec![DISPLAYCONFIG_PATH_INFO::default(); 3];
        let back: Vec<DISPLAYCONFIG_PATH_INFO> = from_bytes(as_bytes(&v)).unwrap();
        assert_eq!(back.len(), 3);
    }
}

/// Activates (attaches) the display path whose source is `gdi_name` while
/// keeping every currently active path as is. Used when Windows remembers a
/// plugged virtual monitor as "detached" for the current monitor set (its
/// display database is keyed by the set of connected monitors). Saved to the
/// database so the next plug of the same virtual monitor comes up attached.
pub fn activate_display(gdi_name: &str) -> Result<()> {
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, QDC_ALL_PATHS,
    };
    use windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_ACTIVE;
    const MODE_IDX_INVALID: u32 = 0xffff_ffff;

    let mut npaths = 0u32;
    let mut nmodes = 0u32;
    let rc = unsafe { GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut npaths, &mut nmodes) };
    if rc != ERROR_SUCCESS {
        return Err(DisplayError::Topology(format!("GetDisplayConfigBufferSizes(all): {rc:?}")));
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); npaths as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nmodes as usize];
    let rc = unsafe {
        QueryDisplayConfig(QDC_ALL_PATHS, &mut npaths, paths.as_mut_ptr(), &mut nmodes, modes.as_mut_ptr(), None)
    };
    if rc != ERROR_SUCCESS {
        return Err(DisplayError::Topology(format!("QueryDisplayConfig(all): {rc:?}")));
    }
    paths.truncate(npaths as usize);
    modes.truncate(nmodes as usize);

    let source_name = |p: &DISPLAYCONFIG_PATH_INFO| -> Option<String> {
        let mut req = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: p.sourceInfo.adapterId,
                id: p.sourceInfo.id,
            },
            ..Default::default()
        };
        (unsafe { DisplayConfigGetDeviceInfo(&mut req.header) } == 0)
            .then(|| crate::wide::from_wide(&req.viewGdiDeviceName))
    };

    let mut selected: Vec<DISPLAYCONFIG_PATH_INFO> =
        paths.iter().filter(|p| p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0).copied().collect();
    if selected.iter().any(|p| source_name(p).as_deref() == Some(gdi_name)) {
        return Ok(()); // already active
    }
    let mut target = *paths
        .iter()
        .find(|p| p.targetInfo.targetAvailable.as_bool() && source_name(p).as_deref() == Some(gdi_name))
        .ok_or_else(|| DisplayError::Topology(format!("no available path for {gdi_name}")))?;
    target.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    target.sourceInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
    target.targetInfo.Anonymous.modeInfoIdx = MODE_IDX_INVALID;
    selected.push(target);

    let rc = unsafe {
        SetDisplayConfig(
            Some(&selected),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
        )
    };
    if rc != ERROR_SUCCESS.0 as i32 {
        return Err(DisplayError::Topology(format!("SetDisplayConfig(activate {gdi_name}) returned {rc}")));
    }
    info!(gdi_name, "activated virtual display path");
    Ok(())
}
