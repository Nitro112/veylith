//! Embeds the host binaries. They must be built first (`tools\release.ps1` does both):
//!   cargo build --release -p veylith-host -p veylith-test-pattern
//! Payload folder: env VEYLITH_PAYLOAD_DIR, default `target/release` of this workspace.
//! Without the payload the installer still compiles (so `cargo build --workspace` works) but
//! refuses to run (`cfg(veylith_no_payload)`).

use std::path::PathBuf;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(veylith_no_payload)");
    println!("cargo::rerun-if-env-changed=VEYLITH_PAYLOAD_DIR");
    let dir = std::env::var_os("VEYLITH_PAYLOAD_DIR").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../../target/release")
    });
    let host = dir.join("veylith-host.exe");
    let pattern = dir.join("test-pattern.exe");
    println!("cargo::rerun-if-changed={}", host.display());
    println!("cargo::rerun-if-changed={}", pattern.display());
    if host.is_file() && pattern.is_file() {
        println!("cargo::rustc-env=VEYLITH_PAYLOAD_HOST={}", host.display());
        println!("cargo::rustc-env=VEYLITH_PAYLOAD_PATTERN={}", pattern.display());
    } else {
        println!("cargo::warning=veylith-setup built without payload ({} missing); run tools\\release.ps1", dir.display());
        println!("cargo::rustc-cfg=veylith_no_payload");
    }
}
