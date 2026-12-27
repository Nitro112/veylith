//! The client is one exe that installs itself (release builds): started from anywhere else
//! (e.g. Downloads), it offers to copy itself to `%LOCALAPPDATA%\Programs\Veylith Client`, add
//! Start menu and desktop shortcuts and an "Installed apps" entry (HKCU; no admin rights), then
//! starts the installed copy. `veylith --uninstall` (what Installed apps runs) removes it again.
//!
//! It also makes sure the Microsoft Edge WebView2 Runtime (the UI) is present, following
//! Microsoft's "Distribute your app and the WebView2 Runtime" (learn.microsoft.com): detection via
//! the EdgeUpdate client key `{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}` value `pv` (HKLM WOW6432Node
//! for per-machine, HKCU for per-user installs), and if missing, the Evergreen Bootstrapper from
//! Microsoft's documented link, run with the user's consent.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{
    IDNO, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_YESNO, MB_YESNOCANCEL, MESSAGEBOX_STYLE, MessageBoxW,
};
use windows::core::{HSTRING, Interface, PCWSTR, w};

const APP: &str = "Veylith Client";
const UNINSTALL_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\VeylithClient";
const WEBVIEW2_CLIENT: &str = "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
const WEBVIEW2_BOOTSTRAPPER: &str = "https://go.microsoft.com/fwlink/p/?LinkId=2124703";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn install_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Programs").join("Veylith Client")
}

fn msg(text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    unsafe { MessageBoxW(None::<HWND>, &HSTRING::from(text), &HSTRING::from("Veylith"), style).0 }
}

/// What `main` should do after the install check.
pub enum Next {
    Run,
    Exit,
}

/// Release builds started outside the install folder offer to install. Returns whether to go on
/// running this process.
pub fn on_start() -> Result<Next> {
    let me = std::env::current_exe()?;
    let target = install_dir().join("veylith.exe");
    let installed_here = me.parent().is_some_and(|p| same_path(p, &install_dir()));
    if !installed_here {
        let text = if target.exists() {
            format!("Update {APP} on this PC with this version ({})?\n\nYes: install and start it.\nNo: just run this copy.", env!("CARGO_PKG_VERSION"))
        } else {
            format!(
                "Install {APP} {} on this PC?\n\nIt is added to the Start menu and the desktop (no administrator rights needed).\n\nYes: install and start it.\nNo: just run this copy.",
                env!("CARGO_PKG_VERSION")
            )
        };
        match msg(&text, MB_YESNOCANCEL | MB_ICONQUESTION) {
            r if r == IDYES.0 => {
                install(&me, &target)?;
                ensure_webview2();
                Command::new(&target).current_dir(install_dir()).spawn().context("starting the installed copy")?;
                return Ok(Next::Exit);
            }
            r if r == IDNO.0 => {}
            _ => return Ok(Next::Exit),
        }
    }
    if !ensure_webview2() {
        return Ok(Next::Exit);
    }
    Ok(Next::Run)
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
    }
}

fn install(me: &Path, target: &Path) -> Result<()> {
    let dir = install_dir();
    std::fs::create_dir_all(&dir)?;
    let data = std::fs::read(me)?;
    // A running installed copy locks the file.
    let mut tries = 0;
    loop {
        match std::fs::write(target, &data) {
            Ok(()) => break,
            Err(e) if tries < 1 => {
                tries += 1;
                msg(&format!("{APP} is running. Close it, then press OK.\n\n({e})"), MB_OK | MB_ICONWARNING);
            }
            Err(e) => bail!("could not write {}: {e}", target.display()),
        }
    }
    for lnk in shortcuts()? {
        if let Some(d) = lnk.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        create_shortcut(&lnk, target, &dir)?;
    }
    register_uninstall(&dir, target, data.len() as u64)?;
    tracing::info!(dir = %dir.display(), "installed");
    Ok(())
}

fn shortcuts() -> Result<Vec<PathBuf>> {
    let roaming = std::env::var_os("APPDATA").context("APPDATA is not set")?;
    let start = PathBuf::from(roaming).join("Microsoft\\Windows\\Start Menu\\Programs").join(format!("{APP}.lnk"));
    let mut v = vec![start];
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let desktop = PathBuf::from(profile).join("Desktop");
        if desktop.is_dir() {
            v.push(desktop.join(format!("{APP}.lnk")));
        }
    }
    Ok(v)
}

fn create_shortcut(lnk: &Path, target: &Path, workdir: &Path) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        link.SetWorkingDirectory(&HSTRING::from(workdir.as_os_str()))?;
        link.SetDescription(&HSTRING::from("Play games streamed from your gaming PC"))?;
        link.SetIconLocation(&HSTRING::from(target.as_os_str()), 0)?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(lnk.as_os_str()), true)?;
    }
    Ok(())
}

fn register_uninstall(dir: &Path, exe: &Path, bytes: u64) -> Result<()> {
    unsafe {
        let mut key = HKEY::default();
        let r = RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(UNINSTALL_KEY), None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None);
        if r.is_err() {
            bail!("creating the uninstall entry failed: {r:?}");
        }
        let set_sz = |name: &str, value: &str| {
            let wide: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
            let b = std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
            RegSetValueExW(key, &HSTRING::from(name), None, REG_SZ, Some(b))
        };
        let set_dw = |name: &str, value: u32| RegSetValueExW(key, &HSTRING::from(name), None, REG_DWORD, Some(&value.to_le_bytes()));
        let results = [
            set_sz("DisplayName", APP),
            set_sz("DisplayVersion", env!("CARGO_PKG_VERSION")),
            set_sz("Publisher", "Veylith"),
            set_sz("InstallLocation", &dir.to_string_lossy()),
            set_sz("DisplayIcon", &exe.to_string_lossy()),
            set_sz("UninstallString", &format!("\"{}\" --uninstall", exe.display())),
            set_dw("NoModify", 1),
            set_dw("NoRepair", 1),
            set_dw("EstimatedSize", (bytes / 1024) as u32),
        ];
        let _ = RegCloseKey(key);
        if let Some(e) = results.into_iter().find(|r| r.is_err()) {
            bail!("writing the uninstall entry failed: {e:?}");
        }
    }
    Ok(())
}

/// `veylith --uninstall`: removes shortcuts, the uninstall entry and the program folder (after
/// this process exits); optionally the pairings and settings.
pub fn uninstall() -> Result<()> {
    if msg(&format!("Remove {APP} from this PC?"), MB_YESNO | MB_ICONQUESTION) != IDYES.0 {
        return Ok(());
    }
    for lnk in shortcuts()? {
        let _ = std::fs::remove_file(lnk);
    }
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(UNINSTALL_KEY));
    }
    if msg("Also remove the pairings and settings of this PC client?", MB_YESNO | MB_ICONQUESTION) == IDYES.0 {
        let _ = std::fs::remove_dir_all(crate::store::data_dir());
    }
    msg(&format!("{APP} was removed."), MB_OK | MB_ICONINFORMATION);
    // The running exe cannot delete itself: a hidden cmd removes the folder a moment later.
    let dir = install_dir();
    use std::os::windows::process::CommandExt;
    // raw_arg: cmd does not understand Rust's \" argument escaping.
    let _ = Command::new("cmd")
        .raw_arg(format!("/s /c \"ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"\"", dir.display()))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    Ok(())
}

fn reg_sz(root: windows::Win32::System::Registry::HKEY, key: &str, value: PCWSTR) -> Option<String> {
    let mut buf = vec![0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe { RegGetValueW(root, &HSTRING::from(key), value, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size)) };
    if r.is_err() {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]))
}

pub fn webview2_installed() -> bool {
    let keys = [
        (HKEY_LOCAL_MACHINE, format!("SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{WEBVIEW2_CLIENT}")),
        (HKEY_LOCAL_MACHINE, format!("SOFTWARE\\Microsoft\\EdgeUpdate\\Clients\\{WEBVIEW2_CLIENT}")),
        (HKEY_CURRENT_USER, format!("Software\\Microsoft\\EdgeUpdate\\Clients\\{WEBVIEW2_CLIENT}")),
    ];
    keys.iter().any(|(root, k)| reg_sz(*root, k, w!("pv")).is_some_and(|v| !v.is_empty() && v != "0.0.0.0"))
}

/// True if WebView2 is (now) available.
fn ensure_webview2() -> bool {
    if webview2_installed() {
        return true;
    }
    let ask = "Veylith needs the Microsoft Edge WebView2 Runtime, which is not installed.\n\nDownload and install it now from Microsoft?";
    if msg(ask, MB_YESNO | MB_ICONWARNING) != IDYES.0 {
        return false;
    }
    match run_bootstrapper() {
        Ok(()) if webview2_installed() => true,
        Ok(()) => {
            msg("The WebView2 Runtime still seems to be missing. Try again, or install it from microsoft.com/edge/webview2.", MB_OK | MB_ICONERROR);
            false
        }
        Err(e) => {
            msg(&format!("Installing the WebView2 Runtime failed: {e:#}"), MB_OK | MB_ICONERROR);
            false
        }
    }
}

fn run_bootstrapper() -> Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Com::Urlmon::URLDownloadToFileW;
    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let path = std::env::temp_dir().join("MicrosoftEdgeWebview2Setup.exe");
    let _ = std::fs::remove_file(&path);
    unsafe { URLDownloadToFileW(None, &HSTRING::from(WEBVIEW2_BOOTSTRAPPER), &HSTRING::from(path.as_os_str()), 0, None)? };
    let wpath = HSTRING::from(path.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("open"),
        lpFile: PCWSTR(wpath.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info)? };
    if !info.hProcess.is_invalid() {
        unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = CloseHandle(info.hProcess);
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn webview2_detected_here() {
        // Windows 11 ships the runtime; this machine is the development PC.
        assert!(super::webview2_installed());
    }
}
