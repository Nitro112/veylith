//! Embeds the Veylith icon (assets/veylith.ico, tools/branding/make_logo.py) as resource 1:
//! the exe's icon in Explorer and shortcuts, and the tray icon (tray.rs loads it).
fn main() {
    println!("cargo::rerun-if-changed=veylith.rc");
    println!("cargo::rerun-if-changed=assets/veylith.ico");
    embed_resource::compile("veylith.rc", embed_resource::NONE).manifest_optional().unwrap();
}
