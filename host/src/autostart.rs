//! Start `veylith-host serve --tray` at user logon via the per-user Run key
//! (HKCU\Software\Microsoft\Windows\CurrentVersion\Run, value "Veylith").
//! Per-user, no elevation; `veylith-host autostart off` or the dashboard removes it.

use anyhow::{Result, bail};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::w;

const KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE: windows::core::PCWSTR = w!("Veylith");

/// The command registered for logon: this executable, `serve --tray`.
pub fn command_line() -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!("\"{}\" serve --tray", exe.display()))
}

/// The registered command, if any.
pub fn get() -> Result<Option<String>> {
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, KEY, VALUE, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size))
    };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if r.is_err() {
        bail!("reading the Run key failed: {r:?}");
    }
    let len = (size as usize / 2).saturating_sub(1);
    Ok(Some(String::from_utf16_lossy(&buf[..len])))
}

pub fn enable() -> Result<String> {
    let cmd = command_line()?;
    let wide: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
    let r = unsafe {
        RegSetKeyValueW(HKEY_CURRENT_USER, KEY, VALUE, REG_SZ.0, Some(wide.as_ptr().cast()), (wide.len() * 2) as u32)
    };
    if r.is_err() {
        bail!("writing the Run key failed: {r:?}");
    }
    tracing::info!(%cmd, "start at logon enabled");
    Ok(cmd)
}

pub fn disable() -> Result<()> {
    let r = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, KEY, VALUE) };
    if r.is_err() && r != ERROR_FILE_NOT_FOUND {
        bail!("removing the Run key value failed: {r:?}");
    }
    tracing::info!("start at logon disabled");
    Ok(())
}

/// `veylith-host autostart [on|off|status]`.
pub fn command(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str).unwrap_or("status") {
        "on" => println!("Veylith will start at logon: {}", enable()?),
        "off" => {
            disable()?;
            println!("Veylith will no longer start at logon");
        }
        "status" => match get()? {
            Some(c) => println!("starts at logon: {c}"),
            None => println!("does not start at logon"),
        },
        other => bail!("unknown autostart option {other} (on | off | status)"),
    }
    Ok(())
}
