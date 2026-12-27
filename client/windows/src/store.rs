//! Client state on disk, under `%LOCALAPPDATA%\Veylith\client`:
//! - `identity\` — this PC's client certificate and key (same format as the host's; SECURITY.md),
//! - `hosts.json` — paired hosts with their pinned certificate fingerprints,
//! - `settings.json` — stream settings,
//! - `art\` — artwork cache (`<id>.<art_rev>.<kind>`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Veylith").join("client")
}

/// A host this PC has paired with. Trust comes from `fingerprint` (pinned at pairing);
/// `addr` is only where it was last seen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnownHost {
    pub name: String,
    pub addr: String,
    pub fingerprint: String,
    #[serde(default)]
    pub last_used: u64,
    /// The PC's MAC address from HELLO_OK, for Wake-on-LAN.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Hosts {
    #[serde(default)]
    pub hosts: Vec<KnownHost>,
}

impl Hosts {
    pub fn load(dir: &Path) -> Self {
        read_json(&dir.join("hosts.json")).unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        write_json(&dir.join("hosts.json"), self)
    }

    pub fn by_fingerprint(&self, fp_hex: &str) -> Option<&KnownHost> {
        self.hosts.iter().find(|h| h.fingerprint == fp_hex)
    }

    /// Adds or updates a host (keyed by fingerprint) and marks it used now.
    pub fn remember(&mut self, name: &str, addr: &str, fp_hex: &str) {
        let now = now_s();
        match self.hosts.iter_mut().find(|h| h.fingerprint == fp_hex) {
            Some(h) => {
                h.name = name.to_string();
                h.addr = addr.to_string();
                h.last_used = now;
            }
            None => self.hosts.push(KnownHost { name: name.into(), addr: addr.into(), fingerprint: fp_hex.into(), last_used: now, mac: None }),
        }
    }
}

/// Stream settings (Settings screen).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// "native" (this PC's monitor) or "1080p" / "1440p" / "2160p".
    pub resolution: String,
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// LAUNCH `audio`: "tv" (here only, muted on the host), "pc" (host only), "both".
    pub audio: String,
    /// Open the stream window full screen.
    pub fullscreen: bool,
    /// "auto" (HEVC when this PC decodes it well), "h264" or "hevc".
    pub codec: String,
    /// Learned: a session in HEVC could not keep up on this PC, so "auto" uses H.264.
    pub auto_h264: bool,
    /// LAUNCH `adaptive_bitrate`: `bitrate_mbps` is the maximum, lowered while frames are lost.
    pub auto_bitrate: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { resolution: "native".into(), fps: 60, bitrate_mbps: 30, audio: "tv".into(), fullscreen: true, codec: "auto".into(), auto_h264: false, auto_bitrate: true }
    }
}

impl Settings {
    pub fn load(dir: &Path) -> Self {
        read_json(&dir.join("settings.json")).unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        write_json(&dir.join("settings.json"), self)
    }

    /// Stream size for LAUNCH: the setting, or the monitor size; never above the monitor or 4K.
    pub fn stream_size(&self, monitor: (u32, u32)) -> (u32, u32) {
        let (w, h) = match self.resolution.as_str() {
            "1080p" => (1920, 1080),
            "1440p" => (2560, 1440),
            "2160p" => (3840, 2160),
            // An explicit "WxH" (settings.json; also used by tests).
            other => other
                .split_once('x')
                .and_then(|(w, h)| Some((w.trim().parse().ok()?, h.trim().parse().ok()?)))
                .unwrap_or(monitor),
        };
        let (w, h) = (w.min(3840), h.min(2160));
        // Even sizes (encoders work in 2x2 chroma blocks).
        (w & !1, h & !1)
    }
}

pub fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    match serde_json::from_str(&text) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(path = %path.display(), "ignoring unreadable file: {e}");
            None
        }
    }
}

/// Atomic write (temp file + rename).
fn write_json<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(v).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

/// Artwork cache file for an entry (id characters outside [A-Za-z0-9_-] replaced).
pub fn art_path(dir: &Path, id: &str, rev: &str, kind: &str) -> PathBuf {
    let base: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    dir.join("art").join(format!("{base}.{}.{kind}", if rev.is_empty() { "0" } else { rev }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remember_updates_by_fingerprint() {
        let mut h = Hosts::default();
        h.remember("PC", "192.168.1.2:48100", "ab");
        h.remember("PC 2", "192.168.1.9:48100", "ab");
        assert_eq!(h.hosts.len(), 1);
        assert_eq!(h.hosts[0].addr, "192.168.1.9:48100");
        assert_eq!(h.by_fingerprint("ab").unwrap().name, "PC 2");
    }

    #[test]
    fn stream_size_caps_and_evens() {
        let s = Settings::default();
        assert_eq!(s.stream_size((2560, 1440)), (2560, 1440));
        assert_eq!(s.stream_size((5120, 2161)), (3840, 2160));
        assert_eq!(s.stream_size((1366, 769)), (1366, 768));
        let s = Settings { resolution: "1080p".into(), ..Default::default() };
        assert_eq!(s.stream_size((2560, 1440)), (1920, 1080));
    }

    #[test]
    fn art_names_are_safe() {
        let p = art_path(Path::new("C:\\x"), "steam:730", "1a2b", "cover");
        assert!(p.ends_with("art\\steam_730.1a2b.cover") || p.ends_with("art/steam_730.1a2b.cover"));
    }
}
