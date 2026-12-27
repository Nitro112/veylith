//! Embeds the Veylith icon (shared with the host: host/assets/veylith.ico) as resource 1.
fn main() {
    println!("cargo::rerun-if-changed=veylith-client.rc");
    println!("cargo::rerun-if-changed=../../host/assets/veylith.ico");
    embed_resource::compile("veylith-client.rc", embed_resource::NONE).manifest_optional().unwrap();
}
