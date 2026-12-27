//! Veylith host installer (`Veylith-Setup-<version>.exe`).
//!
//! Per-user and without admin rights: copies the host into
//! `%LOCALAPPDATA%\Programs\Veylith`, adds a Start menu shortcut and an
//! "Installed apps" entry (HKCU), and optionally starts the host at sign-in
//! (`veylith-host autostart on`, HKCU Run). Drivers are not bundled: setup checks
//! for Parsec VDD and ViGEmBus (`veylith-host drivers`) and, if the user agrees,
//! downloads their official installers from the projects' GitHub releases
//! (pinned URL + SHA-256, see [`DRIVERS`]) and runs them; each asks for
//! administrator rights itself. User data (`%LOCALAPPDATA%\Veylith`: pairings, settings,
//! library) is never touched, also not by the uninstaller.
//!
//! Usage: `veylith-setup [--quiet] [--dir DIR] [--autostart on|off]` installs;
//! `veylith-setup --uninstall [--quiet]` removes (Installed apps runs this).
//! `veylith-setup --install-drivers MASK` only installs drivers (bit 1 Parsec VDD, 2 ViGEmBus, 4 = update
//! Parsec VDD): the Inno Setup wizard (tools/installer) ships this exe as `veylith-drivers.exe` and calls it for
//! the driver checkboxes; exit code = the drivers still missing (`veylith-host drivers` bits) or 1 on error.

#![windows_subsystem = "windows"]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellExecuteW, ShellLink};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, HWND_MESSAGE, IDOK, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING,
    MB_OK, MB_OKCANCEL, MB_YESNO, MESSAGEBOX_STYLE, MessageBoxW, PostMessageW, SW_SHOWNORMAL, WM_COMMAND,
};
use windows::core::{HSTRING, Interface, PCWSTR, w};

const APP: &str = "Veylith";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const UNINSTALL_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Veylith";
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// Tray window class and its Quit command id (host/src/tray.rs).
const TRAY_CLASS: PCWSTR = w!("VeylithTray");
const TRAY_ID_QUIT: usize = 1;
/// Official driver installers: (missing-bit from `veylith-host drivers`, name, URL, SHA-256, file name).
/// Hashes taken from the release assets on 2026-12-18 (parsec-vdd v0.45.1, ViGEmBus v1.22.0); a changed
/// file is refused. ViGEmBus's installer is Authenticode-signed (Nefarius Software Solutions e.U.);
/// ParsecVDisplay's setup is not signed (the driver inside is Parsec's), so the hash is the check.
const DRIVERS: [(i32, &str, &str, &str, &str); 2] = [
    (
        1,
        "Parsec Virtual Display Driver",
        "https://github.com/nomi-san/parsec-vdd/releases/download/v0.45.1/ParsecVDisplay-v0.45-setup.exe",
        "4f317796e092ffa5420f6f1341242f085e8a7bf57a67878192e5fcd89816b759",
        "ParsecVDisplay-v0.45-setup.exe",
    ),
    (
        2,
        "ViGEmBus (virtual controllers)",
        "https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe",
        "89220a7865076b342892f98865f3499fb7c4cfd673159e89d352c360fd014c6a",
        "ViGEmBus_1.22.0_x64_x86_arm64.exe",
    ),
];
/// Hide console windows of helper processes.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(not(veylith_no_payload))]
const PAYLOAD: &[(&str, &[u8])] = &[
    ("veylith-host.exe", include_bytes!(env!("VEYLITH_PAYLOAD_HOST"))),
    ("test-pattern.exe", include_bytes!(env!("VEYLITH_PAYLOAD_PATTERN"))),
];
#[cfg(veylith_no_payload)]
const PAYLOAD: &[(&str, &[u8])] = &[];

struct Opts {
    quiet: bool,
    uninstall: bool,
    dir: PathBuf,
    autostart: Option<bool>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--install-drivers") {
        let mask: i32 = args.get(1).and_then(|m| m.parse().ok()).unwrap_or(0);
        std::process::exit(install_drivers_only(mask));
    }
    let opts = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            msg(&format!("{e:#}"), MB_OK | MB_ICONERROR);
            std::process::exit(2);
        }
    };
    let r = if opts.uninstall { uninstall(&opts) } else { install(&opts) };
    if let Err(e) = r {
        if !opts.quiet {
            msg(&format!("{APP} setup failed:\n\n{e:#}"), MB_OK | MB_ICONERROR);
        }
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}

fn parse_args() -> Result<Opts> {
    let local = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
    let mut o = Opts {
        quiet: false,
        uninstall: false,
        dir: PathBuf::from(local).join("Programs").join(APP),
        autostart: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--quiet" => o.quiet = true,
            "--uninstall" => o.uninstall = true,
            "--dir" => o.dir = args.next().context("--dir needs a path")?.into(),
            "--autostart" => {
                o.autostart = Some(match args.next().as_deref() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => bail!("--autostart needs on or off"),
                })
            }
            other => bail!("unknown option {other}\n\nUsage: veylith-setup [--quiet] [--dir DIR] [--autostart on|off] | --uninstall [--quiet]"),
        }
    }
    // The uninstaller lives in the install folder.
    if o.uninstall {
        if let Some(d) = std::env::current_exe()?.parent() {
            o.dir = d.to_path_buf();
        }
    }
    Ok(o)
}

fn install(o: &Opts) -> Result<()> {
    if PAYLOAD.is_empty() {
        bail!("this veylith-setup was built without the host files; build it with tools\\release.ps1");
    }
    if !o.quiet {
        let text = format!(
            "Install {APP} {VERSION} for this Windows user?\n\nFolder: {}\n\nNo administrator rights are needed. Your paired TVs and settings are kept.",
            o.dir.display()
        );
        if msg(&text, MB_OKCANCEL | MB_ICONQUESTION) != IDOK.0 {
            return Ok(());
        }
    }
    stop_running_host();
    std::fs::create_dir_all(&o.dir).with_context(|| format!("creating {}", o.dir.display()))?;
    let mut bytes = 0u64;
    for (name, data) in PAYLOAD {
        write_retry(&o.dir.join(name), data)?;
        bytes += data.len() as u64;
    }
    let me = std::env::current_exe()?;
    let uninstaller = o.dir.join("veylith-setup.exe");
    if me != uninstaller {
        let data = std::fs::read(&me)?;
        bytes += data.len() as u64;
        write_retry(&uninstaller, &data)?;
    }
    let host = o.dir.join("veylith-host.exe");
    create_shortcut(&shortcut_path()?, &host, "serve --tray", &o.dir)?;
    register_uninstall(&o.dir, &uninstaller, &host, bytes)?;

    // Quiet without --autostart: leave the current choice alone.
    let autostart = match o.autostart {
        Some(v) => Some(v),
        None if o.quiet => None,
        None => Some(
            msg(
                &format!("Start {APP} automatically when you sign in to Windows?\n\nIt waits in the notification area so your TV can always find this PC."),
                MB_YESNO | MB_ICONQUESTION,
            ) == IDYES.0,
        ),
    };
    if let Some(on) = autostart {
        run_host(&host, &["autostart", if on { "on" } else { "off" }])?;
    }

    // Driver check (exit code bits: 1 = Parsec VDD missing, 2 = ViGEmBus missing).
    let check = || Command::new(&host).arg("drivers").creation_flags_hidden().status().ok().and_then(|s| s.code()).unwrap_or(0);
    let code = check();
    let missing: Vec<_> = DRIVERS.iter().filter(|d| code & d.0 != 0).collect();
    if !o.quiet && !missing.is_empty() {
        let list: String = missing.iter().map(|d| format!("  • {}\n", d.1)).collect();
        let text = format!(
            "{APP} needs these drivers, which are not installed:\n\n{list}\nDownload and install them now? Setup gets the official installers from GitHub, checks them and runs them; each one asks for administrator permission."
        );
        if msg(&text, MB_YESNO | MB_ICONWARNING) == IDYES.0 {
            for d in &missing {
                if let Err(e) = install_driver(d.1, d.2, d.3, d.4) {
                    msg(&format!("{} could not be installed: {e:#}\n\nYou can install it later from {}", d.1, d.2), MB_OK | MB_ICONERROR);
                }
            }
            let still = check();
            let left: String = DRIVERS.iter().filter(|d| still & d.0 != 0).map(|d| format!("  • {}\n", d.1)).collect();
            if !left.is_empty() {
                msg(&format!("Still missing:\n\n{left}\nA restart of Windows may be needed, or run setup again."), MB_OK | MB_ICONWARNING);
            }
        }
    }

    if !o.quiet {
        let text = format!(
            "{APP} {VERSION} is installed.\n\nThe first time it starts, Windows Firewall asks about veylith-host: allow it on private networks.\n\nStart {APP} now?"
        );
        if msg(&text, MB_YESNO | MB_ICONINFORMATION) == IDYES.0 {
            Command::new(&host).args(["serve", "--tray"]).current_dir(&o.dir).creation_flags_hidden().spawn()?;
        }
    }
    Ok(())
}

/// `--install-drivers MASK`: downloads, checks and runs the selected official driver installers (each asks for
/// administrator rights itself), then re-checks with `veylith-host drivers` next to this exe. Returns the bits
/// still missing (0 = all fine); errors are shown in a message box.
fn install_drivers_only(mask: i32) -> i32 {
    // Bit 4 (outdated Parsec VDD) means: run the Parsec VDD installer again (it upgrades).
    let want = mask | if mask & 4 != 0 { 1 } else { 0 };
    for d in DRIVERS.iter().filter(|d| want & d.0 != 0) {
        if let Err(e) = install_driver(d.1, d.2, d.3, d.4) {
            msg(&format!("{} could not be installed: {e:#}\n\nYou can install it later from {}", d.1, d.2), MB_OK | MB_ICONERROR);
        }
    }
    let host = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("veylith-host.exe")));
    match host.filter(|h| h.is_file()) {
        Some(h) => Command::new(&h).arg("drivers").creation_flags_hidden().status().ok().and_then(|s| s.code()).unwrap_or(0) & 3,
        None => 0,
    }
}

fn uninstall(o: &Opts) -> Result<()> {
    if !o.quiet {
        let text = format!(
            "Remove {APP} from this PC?\n\nYour paired TVs and settings in %LOCALAPPDATA%\\{APP} are kept, so a reinstall works without pairing again."
        );
        if msg(&text, MB_OKCANCEL | MB_ICONQUESTION) != IDOK.0 {
            return Ok(());
        }
    }
    stop_running_host();
    // Start at sign-in: only remove it if it points at this installation.
    if run_value()?.is_some_and(|v| v.to_ascii_lowercase().contains(&o.dir.to_string_lossy().to_ascii_lowercase())) {
        let host = o.dir.join("veylith-host.exe");
        if host.is_file() {
            let _ = run_host(&host, &["autostart", "off"]);
        }
    }
    let _ = std::fs::remove_file(shortcut_path()?);
    let key = HSTRING::from(UNINSTALL_KEY);
    unsafe {
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &key);
    }
    for (name, _) in [("veylith-host.exe", ()), ("test-pattern.exe", ())] {
        let _ = std::fs::remove_file(o.dir.join(name));
    }
    // This program runs from the folder: a detached cmd removes it after we exit.
    let dir = o.dir.to_string_lossy().into_owned();
    if !dir.trim().is_empty() && o.dir.join("veylith-setup.exe").is_file() {
        // raw_arg: cmd.exe has its own quoting rules (it strips the outer quotes of /c "...").
        use std::os::windows::process::CommandExt;
        Command::new("cmd.exe")
            .raw_arg(format!("/d /c \"ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{dir}\"\""))
            .creation_flags_hidden()
            .spawn()?;
    }
    if !o.quiet {
        msg(&format!("{APP} was removed."), MB_OK | MB_ICONINFORMATION);
    }
    Ok(())
}

/// Asks a running tray host to quit (it stops any game it is streaming) and waits for it.
fn stop_running_host() {
    let find = || unsafe { FindWindowExW(Some(HWND_MESSAGE), None, TRAY_CLASS, PCWSTR::null()).ok() };
    let Some(hwnd) = find() else { return };
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(TRAY_ID_QUIT), LPARAM(0));
    }
    let t = Instant::now();
    while find().is_some() && t.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(500)); // let the process release its executable
}

/// Writes a file, retrying while an old copy is still in use.
fn write_retry(path: &Path, data: &[u8]) -> Result<()> {
    let t = Instant::now();
    loop {
        match std::fs::write(path, data) {
            Ok(()) => return Ok(()),
            Err(e) if t.elapsed() < Duration::from_secs(10) => {
                let _ = e;
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(e) => return Err(e).with_context(|| format!("writing {} (is {APP} still running?)", path.display())),
        }
    }
}

fn run_host(host: &Path, args: &[&str]) -> Result<()> {
    let s = Command::new(host).args(args).creation_flags_hidden().status()?;
    if !s.success() {
        bail!("{} {} failed ({s})", host.display(), args.join(" "));
    }
    Ok(())
}

fn shortcut_path() -> Result<PathBuf> {
    let roaming = std::env::var_os("APPDATA").context("APPDATA is not set")?;
    Ok(PathBuf::from(roaming).join("Microsoft\\Windows\\Start Menu\\Programs").join(format!("{APP}.lnk")))
}

fn create_shortcut(lnk: &Path, target: &Path, args: &str, workdir: &Path) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        link.SetArguments(&HSTRING::from(args))?;
        link.SetWorkingDirectory(&HSTRING::from(workdir.as_os_str()))?;
        link.SetDescription(&HSTRING::from("Stream your PC games to your TV"))?;
        link.SetIconLocation(&HSTRING::from(target.as_os_str()), 0)?;
        let file: IPersistFile = link.cast()?;
        file.Save(&HSTRING::from(lnk.as_os_str()), true)?;
    }
    Ok(())
}

fn register_uninstall(dir: &Path, uninstaller: &Path, icon: &Path, bytes: u64) -> Result<()> {
    unsafe {
        let mut key = HKEY::default();
        let r = RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(UNINSTALL_KEY), None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut key, None);
        if r.is_err() {
            bail!("creating the uninstall entry failed: {r:?}");
        }
        let set_sz = |name: &str, value: &str| {
            let wide: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
            RegSetValueExW(key, &HSTRING::from(name), None, REG_SZ, Some(bytes))
        };
        let set_dw = |name: &str, value: u32| RegSetValueExW(key, &HSTRING::from(name), None, REG_DWORD, Some(&value.to_le_bytes()));
        let results = [
            set_sz("DisplayName", APP),
            set_sz("DisplayVersion", VERSION),
            set_sz("Publisher", APP),
            set_sz("InstallLocation", &dir.to_string_lossy()),
            set_sz("DisplayIcon", &icon.to_string_lossy()),
            set_sz("UninstallString", &format!("\"{}\" --uninstall", uninstaller.display())),
            set_sz("QuietUninstallString", &format!("\"{}\" --uninstall --quiet", uninstaller.display())),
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

/// The current start-at-sign-in command, if any.
fn run_value() -> Result<Option<String>> {
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("Veylith"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size))
    };
    if r.is_err() {
        return Ok(None);
    }
    Ok(Some(String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)])))
}

/// Downloads an official driver installer, checks its SHA-256 and runs it (elevation through the
/// installer's own manifest / UAC prompt), waiting until it exits.
fn install_driver(name: &str, url: &str, sha256: &str, file: &str) -> Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};

    let path = download_verified(url, sha256, file).with_context(|| format!("downloading {name}"))?;
    let wpath = HSTRING::from(path.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("open"),
        lpFile: PCWSTR(wpath.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.with_context(|| format!("starting the {name} installer"))?;
    if !info.hProcess.is_invalid() {
        unsafe {
            WaitForSingleObject(info.hProcess, INFINITE);
            let _ = CloseHandle(info.hProcess);
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// Downloads `url` to %TEMP%\veylith-setup\`file` and checks its SHA-256 (deleted on mismatch).
fn download_verified(url: &str, sha256: &str, file: &str) -> Result<PathBuf> {
    use windows::Win32::System::Com::Urlmon::URLDownloadToFileW;
    let dir = std::env::temp_dir().join("veylith-setup");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(file);
    let _ = std::fs::remove_file(&path);
    unsafe { URLDownloadToFileW(None, &HSTRING::from(url), &HSTRING::from(path.as_os_str()), 0, None)? };
    let data = std::fs::read(&path)?;
    let got: String = ring::digest::digest(&ring::digest::SHA256, &data).as_ref().iter().map(|b| format!("{b:02x}")).collect();
    if got != sha256 {
        let _ = std::fs::remove_file(&path);
        bail!("the downloaded file does not match the expected checksum (got {got})");
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    /// Network test: `cargo test -p veylith-setup -- --ignored`.
    #[test]
    #[ignore]
    fn driver_downloads_match_pinned_hashes() {
        for d in super::DRIVERS {
            let p = super::download_verified(d.2, d.3, d.4).unwrap_or_else(|e| panic!("{}: {e:#}", d.1));
            std::fs::remove_file(p).unwrap();
        }
        let bad = super::download_verified(super::DRIVERS[1].2, &"0".repeat(64), "bad.exe");
        assert!(bad.is_err());
    }
}

#[allow(dead_code)]
fn open_url(url: &str) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(url), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

fn msg(text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    unsafe { MessageBoxW(None::<HWND>, &HSTRING::from(text), &HSTRING::from(format!("{APP} setup")), style).0 }
}

trait HiddenExt {
    fn creation_flags_hidden(&mut self) -> &mut Self;
}

impl HiddenExt for Command {
    fn creation_flags_hidden(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(CREATE_NO_WINDOW)
    }
}
