//! Process-wide Windows setup and small Win32 helpers.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use veylith_display::Rect;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromWindow};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible};
use windows::core::BOOL;

static STOP: AtomicBool = AtomicBool::new(false);

/// Whether `prefix` is narrow enough to identify one game's processes. The
/// host adopts windows of, and at session end closes, every process whose
/// image is under this folder, so drive roots, the Windows folder and the
/// bare Program Files folders are refused.
pub fn is_safe_match_prefix(prefix: &str) -> bool {
    let p = prefix.trim().trim_end_matches(['\\', '/']).replace('/', "\\").to_ascii_lowercase();
    if p.len() < 4 || !p.contains('\\') {
        return false; // "", "c:", "c:\\"
    }
    let env = |k: &str| std::env::var(k).ok().map(|v| v.trim_end_matches('\\').to_ascii_lowercase());
    let windir = env("SystemRoot").unwrap_or_else(|| "c:\\windows".into());
    if p == windir || p.starts_with(&format!("{windir}\\")) {
        return false;
    }
    let roots = [env("ProgramFiles"), env("ProgramFiles(x86)"), env("ProgramW6432"), env("ProgramData"), env("USERPROFILE")];
    !roots.iter().flatten().any(|r| &p == r)
}

/// Asks the process to shut down gracefully (same as Ctrl+C).
pub fn request_stop() {
    STOP.store(true, Ordering::Release);
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::Acquire)
}

unsafe extern "system" fn ctrl_handler(_: u32) -> BOOL {
    STOP.store(true, Ordering::Release);
    BOOL(1) // handled: let the main thread clean up
}

pub fn init_process() {
    unsafe {
        // Desktop Duplication (DuplicateOutput1) and correct window
        // coordinates both need per-monitor v2 DPI awareness.
        if let Err(e) = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) {
            tracing::warn!("SetProcessDpiAwarenessContext failed: {e}");
        }
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
    }
    raise_gpu_priority();
}

/// True if any DXGI adapter is an NVIDIA GPU (PCI vendor 0x10DE).
fn has_nvidia_gpu() -> bool {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return false };
        (0..).map_while(|i| f.EnumAdapters1(i).ok()).any(|a| a.GetDesc1().map(|d| d.VendorId == 0x10DE).unwrap_or(false))
    }
}

/// Raises the host's GPU scheduling priority so capture and encode keep their pace while the game loads the GPU.
///
/// `D3DKMTSetProcessSchedulingPriorityClass` (gdi32, d3dkmthk.h; learn.microsoft.com/windows-hardware/drivers/ddi/
/// d3dkmthk/nf-d3dkmthk-d3dkmtsetprocessschedulingpriorityclass) sets the process's GPU scheduling class; the docs
/// name no privilege requirement. Done like Sunshine (src/platform/windows/display_base.cpp): enable
/// SeIncreaseBasePriorityPrivilege if the token has it (best effort), ask for REALTIME, else HIGH. The device-level
/// part (`IDXGIDevice::SetGPUThreadPriority(7)`) is in veylith-capture. `VEYLITH_GPU_PRIORITY=normal|high|realtime`
/// picks the class (test hook); the result is logged. With an NVIDIA GPU present only HIGH is used: Sunshine's
/// source notes NVIDIA driver bugs where REALTIME "can cause unrecoverable encoding freeze or outright driver crash"
/// (it falls back to HIGH there with HAGS on; we do so always, being unable to test NVIDIA).
/// Measured on the RX 6900 XT without admin rights: REALTIME, HIGH and NORMAL are all granted.
pub fn raise_gpu_priority() {
    use windows::Wdk::Graphics::Direct3D::{
        D3DKMT_SCHEDULINGPRIORITYCLASS, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH, D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
        D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME, D3DKMTSetProcessSchedulingPriorityClass,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_INC_BASE_PRIORITY_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let want = std::env::var("VEYLITH_GPU_PRIORITY").unwrap_or_default();
    let classes: &[(&str, D3DKMT_SCHEDULINGPRIORITYCLASS)] = match want.as_str() {
        "normal" => &[("normal", D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL)],
        "high" => &[("high", D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH)],
        _ if has_nvidia_gpu() => &[("high", D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH)],
        _ => &[("realtime", D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME), ("high", D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH)],
    };
    unsafe {
        let mut token = HANDLE::default();
        let mut privilege = false;
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_ok() {
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(None, SE_INC_BASE_PRIORITY_NAME, &mut luid).is_ok() {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
                };
                // Succeeds without assigning when the token lacks it: GetLastError = ERROR_NOT_ALL_ASSIGNED.
                privilege = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None).is_ok()
                    && windows::Win32::Foundation::GetLastError().is_ok();
            }
            let _ = CloseHandle(token);
        }
        for (name, class) in classes {
            let st = D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), *class);
            if st.is_ok() {
                tracing::info!(class = name, increase_priority_privilege = privilege, "GPU scheduling priority set");
                return;
            }
            tracing::warn!(class = name, status = format!("{:#010x}", st.0), "could not set GPU scheduling priority");
        }
    }
}

/// Marker of PC output devices muted for a client-only sound session (see `EndpointMute`); next to the
/// display recovery record (per PC, not per data folder: it is about this PC's speakers).
pub fn audio_mute_marker() -> PathBuf {
    recovery_path().with_file_name("audio-mute-recovery.txt")
}

pub fn recovery_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Veylith").join("display-recovery.json")
}

#[derive(Debug, Clone)]
pub struct WindowInfo {
    #[allow(dead_code)] // used by game window management in later phases
    pub hwnd: isize,
    pub rect: Rect,
    /// GDI name of the monitor the window is on (by largest overlap).
    pub monitor: Option<String>,
}

/// Visible top-level windows of a process.
pub fn process_windows(pid: u32) -> Vec<WindowInfo> {
    struct Ctx {
        pid: u32,
        out: Vec<WindowInfo>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == ctx.pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let mut r = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut r) }.is_ok() {
                ctx.out.push(WindowInfo {
                    hwnd: hwnd.0 as isize,
                    rect: Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom },
                    monitor: window_monitor(hwnd),
                });
            }
        }
        BOOL(1)
    }
    let mut ctx = Ctx { pid, out: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.out
}

fn window_monitor(hwnd: HWND) -> Option<String> {
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
        if hmon.is_invalid() {
            return None;
        }
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() {
            return None;
        }
        let len = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
        Some(String::from_utf16_lossy(&mi.szDevice[..len]))
    }
}

/// A Job object that kills every process assigned to it when the host
/// process exits for any reason (including a crash). Launched applications
/// therefore never outlive the session that owns their virtual display.
pub struct KillOnCloseJob(windows::Win32::Foundation::HANDLE);

// SAFETY: a job handle is a process-wide kernel handle.
unsafe impl Send for KillOnCloseJob {}
unsafe impl Sync for KillOnCloseJob {}

impl KillOnCloseJob {
    pub fn new() -> windows::core::Result<Self> {
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        unsafe {
            let job = CreateJobObjectW(None, windows::core::PCWSTR::null())?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )?;
            Ok(Self(job))
        }
    }

    pub fn assign(&self, child: &std::process::Child) -> windows::core::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        unsafe {
            AssignProcessToJobObject(self.0, windows::Win32::Foundation::HANDLE(child.as_raw_handle()))
        }
    }
}

impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// A visible top-level window of any process.
#[derive(Debug, Clone)]
pub struct TopWindow {
    pub hwnd: isize,
    pub pid: u32,
    pub rect: Rect,
    pub monitor: Option<String>,
}

/// All visible, titled top-level windows on the desktop.
pub fn all_windows() -> Vec<TopWindow> {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowTextLengthW;
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lparam.0 as *mut Vec<TopWindow>) };
        unsafe {
            if IsWindowVisible(hwnd).as_bool() && GetWindowTextLengthW(hwnd) > 0 {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let mut r = RECT::default();
                if GetWindowRect(hwnd, &mut r).is_ok() {
                    out.push(TopWindow {
                        hwnd: hwnd.0 as isize,
                        pid,
                        rect: Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom },
                        monitor: window_monitor(hwnd),
                    });
                }
            }
        }
        BOOL(1)
    }
    let mut v: Vec<TopWindow> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut Vec<TopWindow> as isize));
    }
    v
}

/// Full image path of a process, if accessible.
pub fn process_image(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

impl KillOnCloseJob {
    /// True if the process belongs to this job (i.e. was started by the
    /// launched app without breaking away).
    pub fn contains(&self, pid: u32) -> bool {
        job_contains(self.0, pid)
    }

    /// Raw job handle (valid while `self` lives).
    pub fn raw(&self) -> isize {
        self.0.0 as isize
    }
}

/// True if `pid` belongs to the job.
pub fn job_contains(job: windows::Win32::Foundation::HANDLE, pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::JobObjects::IsProcessInJob;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let mut result = BOOL(0);
        let ok = IsProcessInJob(h, Some(job), &mut result).is_ok();
        let _ = CloseHandle(h);
        ok && result.as_bool()
    }
}

/// Rectangle of the monitor nearest to a window.
fn window_monitor_rect(hwnd: HWND) -> Option<Rect> {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MONITORINFO};
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }
        let r = mi.rcMonitor;
        Some(Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom })
    }
}

/// A window's client area in screen coordinates (left, top, right, bottom); None if the window is
/// gone, minimized or empty (GetClientRect + ClientToScreen).
pub fn client_rect_on_screen(hwnd_raw: isize) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsIconic, IsWindow};
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r).ok()?;
        let mut p = POINT { x: 0, y: 0 };
        if !ClientToScreen(hwnd, &mut p).as_bool() {
            return None;
        }
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        (w > 0 && h > 0).then_some((p.x, p.y, p.x + w, p.y + h))
    }
}

/// Moves a window onto `target` keeping its size and its offset within its
/// current monitor (clamped so it stays inside `target` where possible).
/// Used for every adopted window: popups, menus and tooltips keep their
/// geometry; a borderless game window that covered its monitor covers the
/// virtual display after the move (games resize on monitor change).
pub fn translate_window(hwnd_raw: isize, target: Rect) -> windows::core::Result<()> {
    // SWP_ASYNCWINDOWPOS: the window may belong to another (possibly hung) process; never block on it.
    use windows::Win32::UI::WindowsAndMessaging::{SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos};
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r)? };
    let mon = window_monitor_rect(hwnd).unwrap_or(Rect { left: 0, top: 0, right: 0, bottom: 0 });
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    // A window larger than the virtual display (a game that sized itself to
    // the primary monitor) is fitted to the display instead.
    if w > target.width() || h > target.height() {
        use windows::Win32::UI::WindowsAndMessaging::{SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};
        return unsafe {
            SetWindowPos(hwnd, None, target.left, target.top, target.width(), target.height(), SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS)
        };
    }
    let clamp = |v: i32, lo: i32, len: i32, size: i32| v.min(lo + (len - size).max(0)).max(lo);
    let x = clamp(target.left + (r.left - mon.left), target.left, target.width(), w);
    let y = clamp(target.top + (r.top - mon.top), target.top, target.height(), h);
    unsafe { SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS) }
}

/// Process id owning the current foreground window (0 if none).
pub fn foreground_pid() -> u32 {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    pid
}

/// Gives `hwnd` the keyboard focus (foreground). Windows only lets a process
/// set the foreground window under conditions listed in the SetForegroundWindow
/// docs (Microsoft Learn); a background host usually fails the plain call, so it
/// then attaches its input queue to the current foreground thread for the call
/// (AttachThreadInput), which lets it take the foreground. Returns whether the
/// window's process owns the foreground afterwards.
pub fn focus_window(hwnd_raw: isize) -> bool {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SW_RESTORE, SetForegroundWindow, ShowWindow,
        IsIconic,
    };
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    let mut target_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if !SetForegroundWindow(hwnd).as_bool() {
            let fg_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let me = GetCurrentThreadId();
            if fg_thread != 0 && fg_thread != me {
                let attached = windows::Win32::System::Threading::AttachThreadInput(me, fg_thread, true).as_bool();
                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(Some(hwnd));
                if attached {
                    let _ = windows::Win32::System::Threading::AttachThreadInput(me, fg_thread, false);
                }
            }
        }
    }
    target_pid != 0 && foreground_pid() == target_pid
}

/// PIDs of running processes whose image path starts with `prefix`
/// (case-insensitive), excluding this process.
pub fn processes_with_image_prefix(prefix: &str) -> Vec<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    let prefix = prefix.to_ascii_lowercase();
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let pid = e.th32ProcessID;
            if pid != std::process::id()
                && process_image(pid).is_some_and(|img| img.to_ascii_lowercase().starts_with(&prefix))
            {
                out.push(pid);
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// `root` and all its descendants (by parent PID, ToolHelp snapshot).
pub fn process_tree(root: u32) -> Vec<u32> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    let mut pairs = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return vec![root] };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            pairs.push((e.th32ProcessID, e.th32ParentProcessID));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    let mut tree = vec![root];
    let mut i = 0;
    while i < tree.len() {
        let p = tree[i];
        for &(pid, parent) in &pairs {
            if parent == p && pid != p && !tree.contains(&pid) {
                tree.push(pid);
            }
        }
        i += 1;
    }
    tree
}

/// Asks a window to close (WM_CLOSE), like clicking its close button.
pub fn close_window(hwnd_raw: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd_raw as *mut std::ffi::c_void)), WM_CLOSE, windows::Win32::Foundation::WPARAM(0), LPARAM(0));
    }
}

pub fn terminate_process(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) else { return false };
        let ok = TerminateProcess(h, 1).is_ok();
        let _ = CloseHandle(h);
        ok
    }
}

/// Machine-wide (per logon session) lock: only one streaming session may
/// manage virtual displays at a time.
/// MAC address ("aa:bb:cc:dd:ee:ff") of the network adapter that has `ip`, for Wake-on-LAN.
/// Microsoft Learn "GetAdaptersAddresses" (call with a size, retry on ERROR_BUFFER_OVERFLOW) and
/// "IP_ADAPTER_ADDRESSES_LH" (FirstUnicastAddress list, PhysicalAddress/PhysicalAddressLength).
pub fn mac_for_ip(ip: std::net::IpAddr) -> Option<String> {
    adapter_addresses().into_iter().find(|a| a.ip == ip).and_then(|a| a.mac)
}

/// The PC's Tailscale IPv4 address, if Tailscale is up: a unicast address in 100.64.0.0/10 (the
/// CGNAT range Tailscale assigns from, https://tailscale.com/kb/1015/100.x-addresses).
pub fn tailscale_ipv4() -> Option<std::net::Ipv4Addr> {
    adapter_addresses().into_iter().find_map(|a| match a.ip {
        std::net::IpAddr::V4(v4) if is_tailscale(v4) => Some(v4),
        _ => None,
    })
}

pub fn is_tailscale(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..=127).contains(&o[1])
}

struct AdapterAddress {
    ip: std::net::IpAddr,
    /// "aa:bb:cc:dd:ee:ff" when the adapter has a 6-byte hardware address.
    mac: Option<String>,
}

/// Every unicast address of every adapter (GetAdaptersAddresses).
fn adapter_addresses() -> Vec<AdapterAddress> {
    use windows::Win32::NetworkManagement::IpHelper::{GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH};
    use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut out = Vec::new();
    for _ in 0..3 {
        // u64 elements keep the buffer aligned for IP_ADAPTER_ADDRESSES_LH.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let p = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
        let r = unsafe { GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(p), &mut size) };
        if r == 111 {
            continue; // ERROR_BUFFER_OVERFLOW: `size` now holds the needed size
        }
        if r != 0 {
            return out;
        }
        let mut a = p;
        while !a.is_null() {
            let ad = unsafe { &*a };
            let mac = (ad.PhysicalAddressLength == 6)
                .then(|| ad.PhysicalAddress[..6].iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":"));
            let mut u = ad.FirstUnicastAddress;
            while !u.is_null() {
                let ua = unsafe { &*u };
                let sa = ua.Address.lpSockaddr;
                let found = unsafe {
                    if sa.is_null() {
                        None
                    } else if (*sa).sa_family == AF_INET {
                        let v4 = &*(sa as *const SOCKADDR_IN);
                        Some(std::net::IpAddr::from(u32::from_be(v4.sin_addr.S_un.S_addr).to_be_bytes()))
                    } else if (*sa).sa_family == AF_INET6 {
                        let v6 = &*(sa as *const SOCKADDR_IN6);
                        Some(std::net::IpAddr::from(v6.sin6_addr.u.Byte))
                    } else {
                        None
                    }
                };
                if let Some(ip) = found {
                    out.push(AdapterAddress { ip, mac: mac.clone() });
                }
                u = ua.Next;
            }
            a = ad.Next;
        }
        return out;
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Shutdown,
    Restart,
    Sleep,
}

impl PowerAction {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "shutdown" => Some(Self::Shutdown),
            "restart" => Some(Self::Restart),
            "sleep" => Some(Self::Sleep),
            _ => None,
        }
    }
}

/// Shuts down, restarts or suspends the PC (POWER from a paired client).
///
/// Shutdown/restart run `shutdown.exe /s|/r /t 0 /c <reason>` (Microsoft Learn "shutdown" command):
/// `/t 0` does not imply `/f`, so apps with unsaved work may still hold the shutdown on the PC's screen
/// rather than losing that work. Sleep: `SetSuspendState(FALSE, FALSE, FALSE)` (Microsoft Learn
/// "SetSuspendState": no hibernation, not forced, wake events stay enabled so Wake-on-LAN still
/// works); the caller needs SE_SHUTDOWN_NAME, which a normal user has but must enable first
/// ("AdjustTokenPrivileges", "Enabling and Disabling Privileges in C++").
pub fn power(action: PowerAction, device: &str) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    let reason = format!("Veylith: requested from {device}");
    match action {
        PowerAction::Shutdown | PowerAction::Restart => {
            let flag = if action == PowerAction::Shutdown { "/s" } else { "/r" };
            let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let st = std::process::Command::new(format!(r"{sys}\System32\shutdown.exe"))
                .args([flag, "/t", "0", "/c", &reason])
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                // No inherited std handles: a host started from another program's console or pipes can
                // hold handles that CreateProcess cannot pass on (ERROR_NOT_SUPPORTED, os error 50).
                // Games are started the same way (testbed.rs).
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            anyhow::ensure!(st.success(), "shutdown.exe exited with {st}");
        }
        PowerAction::Sleep => unsafe {
            use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
            use windows::Win32::Security::{
                AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME,
                TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
            };
            use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token)?;
            let mut luid = LUID::default();
            let r = LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut luid).and_then(|_| {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
                };
                AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None)
            });
            let _ = CloseHandle(token);
            r?;
            tracing::info!(%reason, "going to sleep");
            // BOOLEAN arguments and result (0 = FALSE).
            anyhow::ensure!(windows::Win32::System::Power::SetSuspendState(0, 0, 0) != 0, "SetSuspendState failed");
        },
    }
    Ok(())
}

pub struct SessionLock(windows::Win32::Foundation::HANDLE);

impl SessionLock {
    pub fn acquire() -> anyhow::Result<Self> {
        use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
        use windows::Win32::System::Threading::CreateMutexW;
        unsafe {
            let h = CreateMutexW(None, true, windows::core::w!("Local\\VeylithSession"))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = windows::Win32::Foundation::CloseHandle(h);
                anyhow::bail!("another Veylith session is already running on this PC");
            }
            keep_display_awake();
            Ok(Self(h))
        }
    }
}

/// Turns the monitors back on if Windows switched them off while idle, and keeps them (and the PC)
/// awake while this thread runs the session: with the displays off, Desktop Duplication delivers no
/// frames and the client waits for video forever.
///
/// Microsoft Learn "SetThreadExecutionState": ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED with
/// ES_CONTINUOUS keeps the display and system idle timers reset until the state is cleared or the
/// thread ends. That function does not power on a display that is already off, so one mouse "move"
/// by 0,0 is injected as user input (Microsoft Learn "SendInput", "MOUSEINPUT"); the pointer stays put.
fn keep_display_awake() {
    use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
    use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput};
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } },
        };
        let sent = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        tracing::info!(sent, "woke the displays and keeping them on for the session");
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::System::Power::SetThreadExecutionState(windows::Win32::System::Power::ES_CONTINUOUS);
            let _ = windows::Win32::System::Threading::ReleaseMutex(self.0);
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PowerAction, is_safe_match_prefix, is_tailscale};

    #[test]
    fn tailscale_range() {
        assert!(is_tailscale("100.64.0.1".parse().unwrap()));
        assert!(is_tailscale("100.127.255.254".parse().unwrap()));
        assert!(!is_tailscale("100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale("100.63.255.255".parse().unwrap()));
        assert!(!is_tailscale("192.168.1.10".parse().unwrap()));
    }

    #[test]
    fn power_actions() {
        assert_eq!(PowerAction::parse("shutdown"), Some(PowerAction::Shutdown));
        assert_eq!(PowerAction::parse("restart"), Some(PowerAction::Restart));
        assert_eq!(PowerAction::parse("sleep"), Some(PowerAction::Sleep));
        assert_eq!(PowerAction::parse("hibernate"), None);
        assert_eq!(PowerAction::parse("Shutdown"), None);
    }

    #[test]
    fn match_prefix_safety() {
        assert!(is_safe_match_prefix(r"F:\Games\MyGame"));
        assert!(is_safe_match_prefix(r"D:\SteamLibrary\steamapps\common\Road to Vostok\"));
        assert!(!is_safe_match_prefix(r"C:\"));
        assert!(!is_safe_match_prefix(r"F:"));
        assert!(!is_safe_match_prefix(""));
        assert!(!is_safe_match_prefix(r"C:\Windows\System32\WindowsPowerShell\v1.0"));
        assert!(!is_safe_match_prefix(r"c:\windows"));
        assert!(!is_safe_match_prefix(r"C:\Program Files"));
        assert!(is_safe_match_prefix(r"C:\Program Files\Some Game"));
    }
}
