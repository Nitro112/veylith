//! Veylith PC client: finds Veylith hosts on the LAN, pairs with a PIN, shows the host's library
//! and streams a game into a window (hardware video decoding, low-latency audio, keyboard, mouse
//! and XInput controllers). Same protocol as the Android TV client (PROTOCOL.md v1).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod control;
mod discovery;
mod install;
mod store;
mod stream;
mod ui;
mod wol;

fn main() -> anyhow::Result<()> {
    let dir = store::data_dir();
    std::fs::create_dir_all(&dir)?;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    if cfg!(debug_assertions) {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    } else {
        let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("client.log"))?;
        tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_writer(std::sync::Mutex::new(log)).init();
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Veylith client starting");
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("pair") {
        let addr = args.get(1).ok_or_else(|| anyhow::anyhow!("usage: veylith pair <address> [--pin-file <file>]"))?;
        let pin_file = args.iter().position(|a| a == "--pin-file").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
        return control::pair_cli(addr, pin_file.as_deref());
    }
    if args.first().map(String::as_str) == Some("--uninstall") {
        return install::uninstall();
    }
    // Release builds install themselves when started from elsewhere (not with test options or --portable).
    let testing = args.iter().any(|a| a.starts_with("--auto") || a == "--quit-after" || a == "--portable");
    if !cfg!(debug_assertions) && !testing {
        match install::on_start() {
            Ok(install::Next::Run) => {}
            Ok(install::Next::Exit) => return Ok(()),
            Err(e) => tracing::warn!("install check failed: {e:#}"),
        }
    }
    // Developer/test options: start a game on the last PC automatically, stop after N seconds.
    let opt = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let auto = ui::Auto { launch: opt("--auto-launch"), quit_after_s: opt("--quit-after").and_then(|s| s.parse().ok()) };
    if let Err(e) = ui::run(auto) {
        tracing::error!("{e:#}");
        return Err(e);
    }
    Ok(())
}
