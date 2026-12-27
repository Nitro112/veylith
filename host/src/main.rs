//! Veylith Windows host.
//!
//! Current commands (Phase 1 prototype):
//!
//! * `veylith-host displays`  – list Windows displays and which are virtual.
//! * `veylith-host phase1 [--mode WxH@HZ] [--seconds N] [--out DIR]` – create a
//!   virtual display, run the test pattern on it, capture it, verify, clean up.
//! * `veylith-host recover`   – restore the display layout after a crashed session.

mod audio_test;
mod autostart;
mod backdrop;
mod cadence;
mod desktop_input;
mod legacy;
mod client_test;
mod dashboard;
mod discovery;
mod encode_test;
mod pacer;
mod ratecontrol;
mod pad_test;
mod phase1;
mod pin_dialog;
mod platform;
mod recv_test;
mod server;
mod speedtest;
mod tray;
mod stream;
mod testbed;
mod winhook;

use anyhow::{Context, Result, bail};
use veylith_display::DisplayMode;

fn parse_mode(s: &str) -> Result<DisplayMode> {
    let (res, hz) = s.split_once('@').context("mode must look like 1920x1080@60")?;
    let (w, h) = res.split_once('x').context("mode must look like 1920x1080@60")?;
    Ok(DisplayMode {
        width: w.parse()?,
        height: h.parse()?,
        refresh_hz: hz.trim_end_matches("Hz").parse()?,
    })
}

fn parse_codec(s: &str) -> Result<veylith_encoder::Codec> {
    match s.to_ascii_lowercase().as_str() {
        "h264" | "avc" => Ok(veylith_encoder::Codec::H264),
        "hevc" | "h265" => Ok(veylith_encoder::Codec::Hevc),
        other => bail!("unknown codec {other} (expected h264 or hevc)"),
    }
}

fn main() -> Result<()> {
    let filter = || tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    // `serve --tray`: no console; log to %LOCALAPPDATA%\Veylith\host.log.
    let tray = std::env::args().nth(1).as_deref() == Some("serve") && std::env::args().any(|a| a == "--tray");
    // Only the default data folder is migrated (a test host with --data-dir must not move it).
    let custom_dir = std::env::args().any(|a| a == "--data-dir");
    let migrated = if custom_dir { None } else { legacy::migrate_data_dir(&server::data_dir()) };
    if tray {
        let args: Vec<String> = std::env::args().collect();
        let dir = args.iter().position(|a| a == "--data-dir").and_then(|i| args.get(i + 1)).map_or_else(server::data_dir, Into::into);
        std::fs::create_dir_all(&dir)?;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("host.log"))?;
        tracing_subscriber::fmt().with_env_filter(filter()).with_ansi(false).with_writer(std::sync::Mutex::new(log)).init();
        unsafe {
            let _ = windows::Win32::System::Console::FreeConsole();
        }
    } else {
        tracing_subscriber::fmt().with_env_filter(filter()).init();
    }
    platform::init_process();
    if let Some(m) = migrated {
        tracing::info!("{m}");
    }
    if std::env::args().nth(1).as_deref() == Some("serve") && !custom_dir {
        legacy::migrate_autostart();
    }

    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_else(|| "help".into());
    match cmd.as_str() {
        "displays" => {
            for d in veylith_display::gdi::enumerate() {
                if d.monitor_device_id.is_none() && !d.attached_to_desktop {
                    continue;
                }
                println!(
                    "{:<14} attached={:<5} primary={:<5} adapter={:<32} monitor={:?} rect={:?} mode={}",
                    d.gdi_name,
                    d.attached_to_desktop,
                    d.primary,
                    d.adapter_description,
                    d.monitor_name.as_deref().unwrap_or("-"),
                    d.rect.map(|r| (r.left, r.top, r.right, r.bottom)),
                    d.current_mode.map(|m| m.to_string()).unwrap_or_else(|| "-".into()),
                );
            }
            Ok(())
        }
        "phase1" => {
            let mut opts = phase1::Options::default();
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--mode" => opts.mode = parse_mode(&args.next().context("--mode needs a value")?)?,
                    "--seconds" => opts.seconds = args.next().context("--seconds needs a value")?.parse()?,
                    "--out" => opts.out_dir = args.next().context("--out needs a value")?.into(),
                    other => bail!("unknown argument {other}"),
                }
            }
            let ok = phase1::run(&opts)?;
            if !ok {
                std::process::exit(2);
            }
            Ok(())
        }
        "encode-test" => {
            let mut match_exe: Option<String> = None;
            let mut out_given = false;
            let mut opts = encode_test::Options {
                mode: DisplayMode { width: 1920, height: 1080, refresh_hz: 60 },
                codec: veylith_encoder::Codec::H264,
                seconds: 5.0,
                bitrate_mbps: 20.0,
                out: "run/encode-test.h264".into(),
                app: testbed::App::TestPattern { beep: false },
                bitrate_at: None,
            };
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--mode" => opts.mode = parse_mode(&args.next().context("--mode needs a value")?)?,
                    "--seconds" => opts.seconds = args.next().context("--seconds needs a value")?.parse()?,
                    "--bitrate" => opts.bitrate_mbps = args.next().context("--bitrate needs Mbit/s")?.parse()?,
                    "--codec" => opts.codec = parse_codec(&args.next().context("--codec needs h264|hevc")?)?,
                    "--bitrate-at" => {
                        let v = args.next().context("--bitrate-at needs SECS:MBPS")?;
                        let (a, b) = v.split_once(':').context("--bitrate-at needs SECS:MBPS")?;
                        opts.bitrate_at = Some((a.parse()?, b.parse()?));
                    }
                    "--out" => {
                        opts.out = args.next().context("--out needs a path")?.into();
                        out_given = true;
                    }
                    "--match-exe" => match_exe = Some(args.next().context("--match-exe needs a name")?),
                    "--app" => {
                        opts.app = testbed::App::Exe {
                            path: args.next().context("--app needs a path")?,
                            args: args.by_ref().collect(),
                            match_exe: match_exe.clone(),
                            workdir: None,
                        }
                    }
                    other => bail!("unknown argument {other}"),
                }
            }
            if !out_given && opts.codec == veylith_encoder::Codec::Hevc {
                opts.out = "run/encode-test.hevc".into();
            }
            encode_test::run(&opts)
        }
        "stream" => {
            let mut insecure = false;
            let mut match_exe: Option<String> = None;
            let mut opts = stream::Options {
                mode: DisplayMode { width: 1920, height: 1080, refresh_hz: 60 },
                codec: stream::CodecChoice::Auto,
                bitrate_mbps: 20.0,
                // Loopback only unless --bind says otherwise: the insecure
                // dev stream must never be reachable from the LAN by default.
                bind: format!("127.0.0.1:{}", veylith_protocol::DEFAULT_PORT).parse()?,
                seconds: None,
                app: testbed::App::TestPattern { beep: false },
                client: None,
                audio: stream::AudioRoute::Both,
                game_input: false,
                adaptive_bitrate: false,
                fec_percent: 0,
                audio_opus: false,
                event_pacing: false,
            };
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--insecure-dev-stream" => insecure = true,
                    "--mode" => opts.mode = parse_mode(&args.next().context("--mode needs a value")?)?,
                    "--bitrate" => opts.bitrate_mbps = args.next().context("--bitrate needs Mbit/s")?.parse()?,
                    "--codec" => {
                        let c = args.next().context("--codec needs auto|h264|hevc")?;
                        opts.codec = if c.eq_ignore_ascii_case("auto") {
                            stream::CodecChoice::Auto
                        } else {
                            stream::CodecChoice::Fixed(parse_codec(&c)?)
                        };
                    }
                    "--bind" => opts.bind = args.next().context("--bind needs ADDR:PORT")?.parse()?,
                    "--client" => {
                        let c = args.next().context("--client needs ADDR[:PORT]")?;
                        let c = if c.contains(':') { c } else { format!("{c}:48101") };
                        opts.client = Some(c.parse()?);
                    }
                    "--seconds" => opts.seconds = Some(args.next().context("--seconds needs a value")?.parse()?),
                    "--match-exe" => match_exe = Some(args.next().context("--match-exe needs a name")?),
                    "--app" => {
                        opts.app = testbed::App::Exe {
                            path: args.next().context("--app needs a path")?,
                            args: args.by_ref().collect(),
                            match_exe: match_exe.clone(),
                            workdir: None,
                        }
                    }
                    other => bail!("unknown argument {other}"),
                }
            }
            if !insecure {
                bail!(
                    "`stream` is the unencrypted dev stream (measurement tool); use `veylith-host serve` \
                     for normal use, or pass --insecure-dev-stream to use it anyway (see SECURITY.md)"
                );
            }
            stream::run(&opts)
        }
        "recv-test" => {
            let mut opts = recv_test::Options {
                host: format!("127.0.0.1:{}", veylith_protocol::DEFAULT_PORT).parse()?,
                seconds: 5.0,
                out: "run/recv-test.h264".into(),
                drop_every: 0,
                input_test: false,
                type_text: None,
            };
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--host" => opts.host = args.next().context("--host needs ADDR:PORT")?.parse()?,
                    "--seconds" => opts.seconds = args.next().context("--seconds needs a value")?.parse()?,
                    "--out" => opts.out = args.next().context("--out needs a path")?.into(),
                    "--drop-every" => opts.drop_every = args.next().context("--drop-every needs N")?.parse()?,
                    "--input-test" => opts.input_test = true,
                    other => bail!("unknown argument {other}"),
                }
            }
            recv_test::run(&opts)
        }
        "serve" => {
            let mut opts = server::Options {
                bind: format!("0.0.0.0:{}", veylith_protocol::DEFAULT_PORT).parse()?,
                data_dir: server::data_dir(),
                steam_root: server::default_steam_root(),
                codec: None,
                pin_dialog: true,
                pace_mbps: None,
                tray: false,
                dashboard: false,
            };
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--no-pin-dialog" => opts.pin_dialog = false,
                    "--tray" => opts.tray = true,
                    "--dashboard" => opts.dashboard = true,
                    "--pace-mbps" => opts.pace_mbps = Some(args.next().context("--pace-mbps needs Mbit/s (0 = off)")?.parse()?),
                    "--bind" => opts.bind = args.next().context("--bind needs ADDR:PORT")?.parse()?,
                    "--data-dir" => opts.data_dir = args.next().context("--data-dir needs a path")?.into(),
                    "--steam-root" => opts.steam_root = Some(args.next().context("--steam-root needs a path")?.into()),
                    "--codec" => {
                        let c = args.next().context("--codec needs auto|h264|hevc")?;
                        opts.codec = Some(if c.eq_ignore_ascii_case("auto") {
                            stream::CodecChoice::Auto
                        } else {
                            stream::CodecChoice::Fixed(parse_codec(&c)?)
                        });
                    }
                    other => bail!("unknown argument {other}"),
                }
            }
            server::run(&opts)
        }
        "devices" => server::devices_command(&args.collect::<Vec<_>>()),
        "autostart" => autostart::command(&args.collect::<Vec<_>>()),
        // Driver check for the installer: exit code bit 1 = Parsec VDD missing, bit 2 = ViGEmBus missing,
        // bit 4 = Parsec VDD older than the version the installer offers (PARSEC_VDD_MINOR).
        "drivers" => {
            /// Parsec VDD minor version the installer downloads (v0.45; tools/setup DRIVERS).
            const PARSEC_VDD_MINOR: u32 = 45;
            let vdd = veylith_display::parsec::ParsecVdd::open();
            let minor = vdd.as_ref().ok().and_then(|v| v.version().ok());
            let vigem = veylith_input::vigem::ViGEmBackend::new().map(drop);
            match (&vdd, minor) {
                (Ok(_), Some(m)) => println!("Parsec Virtual Display Driver: found (v0.{m})"),
                (Ok(_), None) => println!("Parsec Virtual Display Driver: found"),
                (Err(_), _) => println!("Parsec Virtual Display Driver: MISSING"),
            }
            println!("ViGEmBus: {}", if vigem.is_ok() { "found" } else { "MISSING" });
            let old = minor.is_some_and(|m| m < PARSEC_VDD_MINOR);
            std::process::exit(i32::from(vdd.is_err()) | (i32::from(vigem.is_err()) << 1) | (i32::from(old) << 2));
        }
        "client-test" => {
            let mut opts = client_test::Options {
                host: format!("127.0.0.1:{}", veylith_protocol::DEFAULT_PORT).parse()?,
                identity_dir: "run/test-client".into(),
                pair: false,
                pin_file: None,
                game: server::TEST_PATTERN_ID.into(),
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 20_000,
                hevc: false,
                audio: "both".into(),
                seconds: 10.0,
                out: "run/client-test.h264".into(),
                input_test: false,
                no_launch: false,
                no_stop: false,
                adjust: None,
                adaptive: false,
                drop_every: 0,
                type_text: None,
                power: None,
            };
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--host" => opts.host = args.next().context("--host needs ADDR:PORT")?.parse()?,
                    "--identity" => opts.identity_dir = args.next().context("--identity needs a dir")?.into(),
                    "--pair" => opts.pair = true,
                    "--pin-file" => opts.pin_file = Some(args.next().context("--pin-file needs a path")?.into()),
                    "--game" => opts.game = args.next().context("--game needs a library id")?,
                    "--mode" => {
                        let m = parse_mode(&args.next().context("--mode needs a value")?)?;
                        (opts.width, opts.height, opts.fps) = (m.width, m.height, m.refresh_hz);
                    }
                    "--bitrate" => opts.bitrate_kbps = (args.next().context("--bitrate needs Mbit/s")?.parse::<f64>()? * 1000.0) as u32,
                    "--hevc" => opts.hevc = true,
                    "--audio" => opts.audio = args.next().context("--audio needs tv|pc|both")?,
                    "--seconds" => opts.seconds = args.next().context("--seconds needs a value")?.parse()?,
                    "--out" => opts.out = args.next().context("--out needs a path")?.into(),
                    "--input-test" => opts.input_test = true,
                    "--no-launch" => opts.no_launch = true,
                    "--no-stop" => opts.no_stop = true,
                    "--adaptive" => opts.adaptive = true,
                    "--drop-every" => opts.drop_every = args.next().context("--drop-every needs N")?.parse()?,
                    "--type-text" => opts.type_text = Some(args.next().context("--type-text needs text")?),
                    "--power" => opts.power = Some(args.next().context("--power needs shutdown|restart|sleep")?),
                    "--adjust-bitrate" => {
                        let kbps = (args.next().context("--adjust-bitrate needs Mbit/s")?.parse::<f64>()? * 1000.0) as u32;
                        opts.adjust.get_or_insert_with(Default::default).bitrate_kbps = Some(kbps);
                    }
                    "--adjust-monitor" => {
                        let m = args.next().context("--adjust-monitor needs a 0-based monitor index")?.parse()?;
                        opts.adjust.get_or_insert_with(Default::default).monitor = Some(m);
                    }
                    "--adjust-audio" => {
                        let a = args.next().context("--adjust-audio needs tv|pc|both")?;
                        opts.adjust.get_or_insert_with(Default::default).audio = Some(a);
                    }
                    other => bail!("unknown argument {other}"),
                }
            }
            client_test::run(&opts)
        }
        "audio-test" => {
            let mut opts = audio_test::Options { pid: 0, seconds: 5.0, out: "run/audio-test.wav".into(), mute_half: false, session_volume: None, mute: false, leave: false, unmute: false, endpoint_volume: None, endpoint_mute: false };
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--mute-half" => opts.mute_half = true,
                    "--mute" => opts.mute = true,
                    "--leave" => opts.leave = true,
                    "--unmute" => opts.unmute = true,
                    "--endpoint-mute" => opts.endpoint_mute = true,
                    "--endpoint-volume" => opts.endpoint_volume = Some(args.next().context("--endpoint-volume needs 0.0-1.0")?.parse()?),
                    "--session-volume" => opts.session_volume = Some(args.next().context("--session-volume needs 0.0-1.0")?.parse()?),
                    "--pid" => opts.pid = args.next().context("--pid needs a process id")?.parse()?,
                    "--seconds" => opts.seconds = args.next().context("--seconds needs a value")?.parse()?,
                    "--out" => opts.out = args.next().context("--out needs a path")?.into(),
                    other => bail!("unknown argument {other}"),
                }
            }
            if opts.pid == 0 {
                bail!("audio-test needs --pid PID (the process tree whose audio is captured)");
            }
            audio_test::run(&opts)
        }
        "pad-test" => pad_test::run(),
        "xinput" => {
            pad_test::print_xinput();
            Ok(())
        }
        "recover" => {
            let manager = veylith_display::DisplayManager::new(
                std::sync::Arc::new(NoBackend),
                platform::recovery_path(),
            );
            if !manager.recover_if_needed()? {
                println!("no recovery record found; nothing to do");
            }
            Ok(())
        }
        _ => {
            println!("usage: veylith-host <serve [--bind ADDR:PORT] [--codec auto|h264|hevc] [--steam-root DIR] [--data-dir DIR] | devices [list | remove FP] | client-test [--host ADDR:PORT] [--pair [--pin-file F]] [--game ID] [--mode M] [--bitrate MBPS] [--hevc] [--seconds N] [--input-test] [--no-launch] | displays | phase1 [--mode WxH@HZ] [--seconds N] [--out DIR] | encode-test [--mode WxH@HZ] [--codec h264|hevc] [--seconds N] [--bitrate MBPS] [--out FILE] [--match-exe NAME] [--app EXE ARGS..] | stream --insecure-dev-stream [--mode M] [--codec auto|h264|hevc] [--bitrate MBPS] [--bind ADDR:PORT] [--client TV_IP] [--seconds N] [--match-exe NAME] [--app EXE ARGS..] | recv-test [--host ADDR:PORT] [--seconds N] [--out FILE] [--drop-every N] | audio-test --pid PID [--seconds N] [--out FILE.wav] [--session-volume 0..1] [--mute] [--leave] [--unmute] [--endpoint-volume 0..1] [--endpoint-mute] | pad-test | xinput | recover>");
            Ok(())
        }
    }
}

/// Backend used by `recover`, which only needs the saved snapshot.
struct NoBackend;
impl veylith_display::VirtualDisplayBackend for NoBackend {
    fn name(&self) -> &str {
        "none"
    }
    fn owns_adapter(&self, _: &str) -> bool {
        false
    }
    fn plug(&self) -> veylith_display::Result<veylith_display::BackendDisplayId> {
        Err(veylith_display::DisplayError::Driver("no backend".into()))
    }
    fn unplug(&self, _: veylith_display::BackendDisplayId) -> veylith_display::Result<()> {
        Ok(())
    }
}
