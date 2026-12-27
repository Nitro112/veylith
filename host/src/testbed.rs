//! Shared setup for hardware tests and the dev stream: a virtual display with
//! an application running on it and a capture of that display.

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use veylith_capture::DisplayCapture;
use veylith_display::parsec::ParsecVdd;
use veylith_display::{DisplayManager, DisplayMode, VirtualDisplay, VirtualDisplayBackend};
use tracing::info;

use crate::platform::{self, KillOnCloseJob};

/// What to run on the virtual display.
#[derive(Debug, Clone)]
pub enum App {
    /// The built-in animated test pattern.
    TestPattern { beep: bool },
    /// An arbitrary executable started by the host user (dev only; the
    /// production path launches library entries, SECURITY.md).
    /// `match_exe`: file name or path prefix of the process that will own the
    /// game window when it is not our child (launchers, Steam, packaged apps).
    Exe { path: String, args: Vec<String>, match_exe: Option<String>, workdir: Option<std::path::PathBuf> },
    /// The host's own desktop: the primary monitor is captured as it is, at
    /// its own resolution (see [`desktop_mode`]); no virtual display, nothing
    /// launched, nothing moved or closed. Audio: everything except the host.
    Desktop,
}

/// Monitors a Desktop session can show, left to right (then top to bottom) as arranged in Windows.
/// Parsec virtual displays (monitor id `PSCCDD0`) are left out.
pub fn desktop_monitors() -> Vec<(String, veylith_display::Rect)> {
    let mut v: Vec<_> = veylith_display::gdi::attached()
        .into_iter()
        .filter(|d| !d.monitor_device_id.as_deref().is_some_and(|id| id.contains("PSCCDD0")))
        .filter_map(|d| Some((d.gdi_name, d.rect?)))
        .collect();
    v.sort_by_key(|(_, r)| (r.left, r.top));
    v
}

/// GDI name and current mode of the primary monitor (what [`App::Desktop`] streams).
pub fn primary_display() -> Option<(String, DisplayMode)> {
    veylith_display::gdi::attached().into_iter().find(|d| d.primary).and_then(|d| Some((d.gdi_name, d.current_mode?)))
}

/// Keeps the launched app's windows on the virtual display.
///
/// A window is adopted if it appeared after launch (never touch windows that
/// already existed, e.g. the user's own apps) and its process is in our Job
/// object or its image matches `match_exe`. Adopted windows not fully on the
/// virtual display are moved there. Borderless/windowed games follow; true
/// exclusive-fullscreen games may not (ARCHITECTURE R-6).
pub struct WindowGuard {
    pub preexisting: std::collections::HashSet<isize>,
    pub match_exe: Option<String>,
    own_pid: u32,
    pub moves: u64,
    /// A window of the game itself (not a launcher dialog) has been seen.
    pub game_window_seen: bool,
    /// The game window to give the focus to, and when it appeared: games may run slower or ignore
    /// input in the background (e.g. a background fps cap). Retried until it holds or [`FOCUS_FOR`].
    focus: Option<(isize, u32, Instant)>,
    /// The game's main window (first window of the game itself).
    pub game_hwnd: Option<isize>,
}

/// How long after the game window appeared the host keeps trying to focus it.
const FOCUS_FOR: Duration = Duration::from_secs(10);

impl WindowGuard {
    pub fn new(match_exe: Option<String>) -> Self {
        Self {
            preexisting: platform::all_windows().into_iter().map(|w| w.hwnd).collect(),
            match_exe: match_exe.map(|m| m.to_ascii_lowercase()),
            own_pid: std::process::id(),
            moves: 0,
            game_window_seen: false,
            focus: None,
            game_hwnd: None,
        }
    }

    fn adopts(&self, w: &platform::TopWindow, job: &KillOnCloseJob) -> bool {
        if self.preexisting.contains(&w.hwnd) || w.pid == self.own_pid {
            return false;
        }
        if job.contains(w.pid) {
            return true;
        }
        let Some(m) = &self.match_exe else { return false };
        platform::process_image(w.pid).is_some_and(|img| {
            let img = img.to_ascii_lowercase();
            img.starts_with(m.as_str()) || img.rsplit('\\').next() == Some(m.as_str())
        })
    }

    /// Returns the adopted windows after moving stray ones.
    pub fn enforce(&mut self, job: &KillOnCloseJob, gdi_name: &str, rect: veylith_display::Rect) -> usize {
        let mut adopted = 0;
        for w in platform::all_windows() {
            if !self.adopts(&w, job) {
                continue;
            }
            adopted += 1;
            // For launcher-started games only windows of processes under the
            // install directory count as "the game"; job members may be the
            // launcher itself.
            let is_game = match self.match_exe.as_deref().filter(|m| m.contains('\\')) {
                Some(prefix) => platform::process_image(w.pid).is_some_and(|i| i.to_ascii_lowercase().starts_with(prefix)),
                None => true,
            };
            if is_game && !self.game_window_seen {
                info!(hwnd = w.hwnd, pid = w.pid, "game window appeared");
                self.game_window_seen = true;
                self.focus = Some((w.hwnd, w.pid, Instant::now()));
                self.game_hwnd = Some(w.hwnd);
            }
            // On the virtual display already (by largest overlap; maximized windows overhang the
            // monitor by their invisible borders, so containment is not required).
            if w.monitor.as_deref() != Some(gdi_name) {
                info!(hwnd = w.hwnd, pid = w.pid, from = ?w.rect, monitor = ?w.monitor, "moving app window to the virtual display");
                match platform::translate_window(w.hwnd, rect) {
                    Ok(()) => self.moves += 1,
                    Err(e) => tracing::warn!(hwnd = w.hwnd, "could not move window: {e}"),
                }
            }
        }
        self.keep_focus();
        adopted
    }

    /// Focuses the game window until its process owns the foreground (logged once), for [`FOCUS_FOR`].
    fn keep_focus(&mut self) {
        let Some((hwnd, pid, since)) = self.focus else { return };
        if platform::foreground_pid() == pid {
            info!(hwnd, pid, after_ms = since.elapsed().as_millis() as u64, "game window has the focus");
            self.focus = None;
        } else if since.elapsed() >= FOCUS_FOR {
            tracing::warn!(hwnd, pid, fg = platform::foreground_pid(), "could not give the game window the focus");
            self.focus = None;
        } else {
            platform::focus_window(hwnd);
        }
    }
}

pub struct Testbed {
    // Drop order matters: capture, then the app, then the display.
    pub capture: DisplayCapture,
    child: Option<Child>,
    _backdrop: Option<crate::backdrop::Backdrop>,
    _hook: Option<crate::winhook::WindowHook>,
    job: KillOnCloseJob,
    guard: WindowGuard,
    last_guard: Instant,
    display: Option<VirtualDisplay>,
    _manager: Option<DisplayManager>,
    _backend: Option<Arc<ParsecVdd>>,
    _lock: platform::SessionLock,
    /// Launched program is a launcher (kept outside the Job, never killed by us).
    launcher: bool,
    /// GDI name of the captured display.
    capture_name: String,
    /// [`App::Desktop`]: the primary monitor, nothing launched.
    desktop: bool,
    /// Stream size: the virtual display's actual mode (may differ from the request when the driver
    /// does not offer it), or the scaled Desktop size.
    mode: DisplayMode,
}

impl Testbed {
    /// The game window's client area in captured-frame pixels (left, top, right, bottom), if the
    /// window exists, lies on the virtual display and is a plausible size. Used when the game runs
    /// the display at another resolution than its window (crop instead of streaming the whole display).
    pub fn game_crop(&self) -> Option<(i32, i32, i32, i32)> {
        let hwnd = self.guard.game_hwnd?;
        let d = self.display.as_ref()?.rect();
        let r = platform::client_rect_on_screen(hwnd)?;
        let (cw, ch) = self.capture.size();
        let l = (r.0 - d.left).clamp(0, cw as i32);
        let t = (r.1 - d.top).clamp(0, ch as i32);
        let rr = (r.2 - d.left).clamp(0, cw as i32);
        let b = (r.3 - d.top).clamp(0, ch as i32);
        ((rr - l) >= 320 && (b - t) >= 200).then_some((l, t, rr, b))
    }

    /// The virtual display's desktop rectangle (None in Desktop sessions).
    pub fn display_rect(&self) -> Option<veylith_display::Rect> {
        self.display.as_ref().map(|d| d.rect())
    }

    pub fn mode(&self) -> DisplayMode {
        self.mode
    }

    pub fn start(mode: DisplayMode, app: &App) -> Result<Self> {
        let lock = platform::SessionLock::acquire()?;
        if matches!(app, App::Desktop) {
            return Self::start_desktop(mode, lock);
        }
        let backend = Arc::new(ParsecVdd::open().context("opening Parsec Virtual Display Driver")?);
        let manager = DisplayManager::new(
            Arc::clone(&backend) as Arc<dyn VirtualDisplayBackend>,
            platform::recovery_path(),
        );
        manager.recover_if_needed()?;
        let display = manager.create(mode)?;
        let r = display.rect();

        let mut cmd = match app {
            App::TestPattern { beep } => {
                let exe = std::env::current_exe()?.with_file_name("test-pattern.exe");
                let mut c = Command::new(exe);
                c.args(["--rect", &format!("{},{},{},{}", r.left, r.top, r.width(), r.height())]);
                if *beep {
                    c.arg("--beep");
                }
                c
            }
            App::Desktop => unreachable!("handled above"),
            App::Exe { path, args, workdir, .. } => {
                let mut c = Command::new(path);
                c.args(args);
                // Default: the exe's own directory (many games expect it).
                if let Some(dir) = workdir.clone().or_else(|| std::path::Path::new(path).parent().map(|p| p.to_path_buf())) {
                    if dir.is_dir() {
                        c.current_dir(dir);
                    }
                }
                c
            }
        };
        let match_exe = match app {
            App::Exe { match_exe, .. } => match_exe.clone(),
            App::TestPattern { .. } | App::Desktop => None,
        };
        // A folder prefix that would match unrelated programs (System32,
        // a drive root, ...) is ignored: the Job object still covers the
        // launched process tree.
        let match_exe = match match_exe {
            Some(m) if m.contains('\\') && !platform::is_safe_match_prefix(&m) => {
                tracing::warn!(prefix = %m, "ignoring a game folder that is too broad");
                None
            }
            other => other,
        };
        let backdrop = crate::backdrop::Backdrop::show(r)?;
        let mut guard = WindowGuard::new(match_exe.clone());
        let job = KillOnCloseJob::new()?;
        let hook = crate::winhook::WindowHook::start(crate::winhook::HookTarget {
            job: job.raw(),
            preexisting: guard.preexisting.clone(),
            match_exe: match_exe.as_ref().map(|m| m.to_ascii_lowercase()),
            rect: r,
        })?;
        let is_test_pattern = matches!(app, App::TestPattern { .. });
        // Explicit handles: inheriting the host's own stdin/stderr fails with "request not supported"
        // (os error 50) when the host runs without a usable console (started hidden / from the tray).
        cmd.stdin(Stdio::null()).stderr(Stdio::null());
        cmd.stdout(if is_test_pattern { Stdio::piped() } else { Stdio::null() });
        let mut child = cmd.spawn().context("launching application")?;
        // Launcher-started games (a game folder is set, e.g. Steam): the launched program may become the
        // launcher itself (steam.exe starts Steam when it is not running). It must not join our
        // kill-on-close Job (Steam would be adopted and closed with the session); the game is tracked by
        // its folder instead.
        let launcher = match_exe.as_deref().is_some_and(|m| m.contains('\\'));
        if launcher {
            tracing::info!("launcher-started game: tracking it by its folder, launcher kept outside the session job");
        } else {
            job.assign(&child)?;
        }
        let pid = child.id();

        // The test pattern prints READY after its swap chain exists (D3D
        // device creation in a fresh process can take >1 s); wait for it so
        // measurements don't include app start-up.
        if is_test_pattern {
            use std::io::BufRead;
            let stdout = child.stdout.take().context("test pattern stdout")?;
            let mut line = String::new();
            std::io::BufReader::new(stdout).read_line(&mut line)?;
            anyhow::ensure!(line.starts_with("READY"), "test pattern did not start: {line:?}");
        }

        // Wait for the app's first window (ours or, for launchers, a
        // matching process's) and keep it on the virtual display.
        let start = Instant::now();
        while guard.enforce(&job, display.gdi_name(), r) == 0 {
            if start.elapsed() > Duration::from_secs(10) {
                // Launchers may take longer and some processes never show a
                // window; the guard keeps adopting windows during the session.
                tracing::warn!("no application window yet after 10 s; continuing; the window guard keeps watching");
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = pid;

        let mut capture = DisplayCapture::open(display.gdi_name())?;
        wait_for_steady_frames(&mut capture)?;
        let actual_mode = display.mode();
        Ok(Self {
            mode: actual_mode,
            capture,
            child: Some(child),
            _backdrop: Some(backdrop),
            _hook: Some(hook),
            job,
            guard,
            last_guard: Instant::now(),
            capture_name: display.gdi_name().to_owned(),
            display: Some(display),
            _manager: Some(manager),
            _backend: Some(backend),
            _lock: lock,
            launcher,
            desktop: false,
        })
    }

    /// [`App::Desktop`]: capture the primary monitor. `mode` is the stream size: the
    /// monitor's size or smaller with the same aspect ratio (the stream loop scales).
    fn start_desktop(mode: DisplayMode, lock: platform::SessionLock) -> Result<Self> {
        let (name, current) = primary_display().context("no primary display found")?;
        let mut capture = DisplayCapture::open(&name)?;
        capture.set_track_pointer(true);
        let (w, h) = capture.size();
        anyhow::ensure!(
            mode.width <= w && mode.height <= h,
            "primary display is {w}x{h}, smaller than the session's {}x{}",
            mode.width,
            mode.height
        );
        info!(display = %name, %current, stream = %mode, "desktop session: capturing the primary display");
        Ok(Self {
            mode,
            capture,
            child: None,
            _backdrop: None,
            _hook: None,
            job: KillOnCloseJob::new()?,
            guard: WindowGuard::new(None),
            last_guard: Instant::now(),
            display: None,
            _manager: None,
            _backend: None,
            _lock: lock,
            launcher: false,
            capture_name: name,
            desktop: true,
        })
    }

    /// Desktop sessions: capture monitor `index` of [`desktop_monitors`] instead, and put the mouse
    /// pointer in its middle. The new capture has its own D3D11 device: the caller rebuilds everything
    /// made on the old one (encoder, scaler, pointer overlay). Ok(false) when it is already shown.
    pub fn switch_monitor(&mut self, index: usize) -> Result<bool> {
        anyhow::ensure!(self.desktop, "only Desktop sessions can switch monitors");
        let (name, rect) = desktop_monitors().get(index).cloned().context("no such monitor")?;
        if name == self.capture_name {
            return Ok(false);
        }
        let mut capture = DisplayCapture::open(&name)?;
        capture.set_track_pointer(true);
        self.capture = capture;
        info!(display = %name, ?rect, index, "desktop session: switched monitor");
        self.capture_name = name;
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetCursorPos((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2)
        };
        Ok(true)
    }

    /// GDI name of the captured display.
    pub fn gdi_name(&self) -> &str {
        &self.capture_name
    }

    /// What to capture audio from: the game's process tree, or for the desktop
    /// everything except the host itself.
    pub fn audio_target(&self) -> Option<veylith_audio::LoopbackTarget> {
        if self.desktop {
            return Some(veylith_audio::LoopbackTarget::AllExcept(std::process::id()));
        }
        self.audio_pid().map(veylith_audio::LoopbackTarget::ProcessTree)
    }

    /// PID of the launched process (root of the tree whose audio we capture).
    pub fn app_pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    /// Process whose audio tree to capture: for launcher-started games the
    /// oldest process under the game's install directory (once it exists),
    /// otherwise the launched process.
    pub fn audio_pid(&self) -> Option<u32> {
        if let Some(prefix) = self.guard.match_exe.as_deref().filter(|m| m.contains('\\')) {
            return platform::processes_with_image_prefix(prefix).into_iter().min();
        }
        self.app_pid()
    }

    /// Whether the game is running: for launcher-started games any process
    /// under the install directory, otherwise the launched process.
    pub fn app_alive(&mut self) -> bool {
        if self.desktop {
            return true;
        }
        if let Some(prefix) = self.guard.match_exe.as_deref().filter(|m| m.contains('\\')) {
            return !platform::processes_with_image_prefix(prefix).is_empty();
        }
        self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Whether the game has shown a window yet (launchers can take minutes).
    pub fn game_window_seen(&self) -> bool {
        self.desktop || self.guard.game_window_seen
    }

    /// Re-applies window placement at most every 500 ms (apps create new
    /// windows, launchers hand over to the game). Call from the frame loop.
    pub fn maintain(&mut self) {
        if self.desktop {
            return;
        }
        if self.last_guard.elapsed() >= Duration::from_millis(500) {
            self.last_guard = Instant::now();
            let d = self.display.as_ref().expect("display alive");
            let (name, rect) = (d.gdi_name().to_owned(), d.rect());
            self.guard.enforce(&self.job, &name, rect);
        }
    }

    /// Orderly teardown with error reporting (Drop does the same silently).
    pub fn finish(mut self) -> Result<()> {
        self.stop_app();
        if let Some(d) = self.display.take() {
            d.release()?;
        }
        Ok(())
    }

    fn stop_app(&mut self) {
        // Launcher-started game (outside our Job): close its windows
        // politely, give it 5 s to save/exit, then terminate what remains
        // under its install directory.
        if let Some(prefix) = self.guard.match_exe.clone().filter(|m| m.contains('\\')) {
            if !platform::is_safe_match_prefix(&prefix) {
                tracing::warn!(%prefix, "game folder is too broad; not closing processes by folder");
                return self.kill_child();
            }
            let pids = platform::processes_with_image_prefix(&prefix);
            if !pids.is_empty() {
                info!(?pids, "closing game processes");
                for w in platform::all_windows().into_iter().filter(|w| pids.contains(&w.pid)) {
                    platform::close_window(w.hwnd);
                }
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(5) && !platform::processes_with_image_prefix(&prefix).is_empty() {
                    std::thread::sleep(Duration::from_millis(200));
                }
                for pid in platform::processes_with_image_prefix(&prefix) {
                    tracing::warn!(pid, "game did not exit in 5 s; terminating");
                    platform::terminate_process(pid);
                }
            }
        }
        self.kill_child();
    }

    fn kill_child(&mut self) {
        if self.launcher {
            // e.g. steam.exe may *be* Steam now: never kill it, just forget the handle.
            self.child = None;
            return;
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Testbed {
    fn drop(&mut self) {
        self.stop_app();
    }
}

/// Waits until DWM delivers frames steadily. Right after a virtual display is
/// created and its mode changed, DWM delivers one frame and then pauses for
/// about 1.4 s (observed). Stream start-up waits
/// it out instead of measuring or sending it.
fn wait_for_steady_frames(capture: &mut DisplayCapture) -> Result<()> {
    let start = Instant::now();
    let mut last = None::<Instant>;
    let mut streak = 0;
    while start.elapsed() < Duration::from_secs(5) {
        if capture.next_frame(100)?.is_some() {
            let now = Instant::now();
            if last.is_some_and(|l| now.duration_since(l) < Duration::from_millis(100)) {
                streak += 1;
            } else {
                streak = 0;
            }
            last = Some(now);
            if streak >= 10 {
                info!(after_ms = start.elapsed().as_millis() as u64, "capture delivering frames steadily");
                return Ok(());
            }
        }
    }
    tracing::warn!("no steady frame flow within 5 s (static content?); continuing");
    Ok(())
}
