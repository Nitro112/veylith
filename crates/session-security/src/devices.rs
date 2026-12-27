//! Paired-device store (`paired.json`): the host's list of authorised client
//! fingerprints. The same type works as a client-side "pinned hosts" store.
//!
//! Format: `{"version":1,"devices":[{"fingerprint":"<64 hex>","name":"…",
//! "paired_at":<unix seconds>}]}`. Writes go to a temp file that is then
//! renamed over the old one, so a crash never leaves a truncated list.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::identity::Fingerprint;

/// Maximum stored name length (characters). Names come from the network.
pub const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub fingerprint: Fingerprint,
    pub name: String,
    /// Unix seconds.
    pub paired_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct FileFormat {
    version: u32,
    devices: Vec<PairedDevice>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path}: invalid paired-device file: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{path}: unsupported version {version}")]
    Version { path: PathBuf, version: u32 },
}

#[derive(Debug)]
pub struct PairedDevices {
    path: PathBuf,
    devices: Vec<PairedDevice>,
}

/// Strips control characters, trims, limits length; empty → "Unnamed device".
pub fn sanitize_name(name: &str) -> String {
    let s: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_CHARS)
        .collect();
    let s = s.trim();
    if s.is_empty() {
        "Unnamed device".into()
    } else {
        s.into()
    }
}

impl PairedDevices {
    /// Loads the store; a missing file is an empty store.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        let devices = match fs::read(&path) {
            Ok(bytes) => {
                let f: FileFormat =
                    serde_json::from_slice(&bytes).map_err(|e| StoreError::Parse {
                        path: path.clone(),
                        source: e,
                    })?;
                if f.version != 1 {
                    return Err(StoreError::Version {
                        path,
                        version: f.version,
                    });
                }
                f.devices
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(StoreError::Io { path, source: e }),
        };
        Ok(Self { path, devices })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn contains(&self, fp: &Fingerprint) -> bool {
        self.devices.iter().any(|d| d.fingerprint == *fp)
    }

    pub fn get(&self, fp: &Fingerprint) -> Option<&PairedDevice> {
        self.devices.iter().find(|d| d.fingerprint == *fp)
    }

    pub fn list(&self) -> &[PairedDevice] {
        &self.devices
    }

    /// Adds (or renames/re-dates) a device and saves.
    pub fn add(&mut self, fp: Fingerprint, name: &str) -> Result<(), StoreError> {
        let paired_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let dev = PairedDevice {
            fingerprint: fp,
            name: sanitize_name(name),
            paired_at,
        };
        match self.devices.iter_mut().find(|d| d.fingerprint == fp) {
            Some(d) => *d = dev,
            None => self.devices.push(dev),
        }
        self.save()
    }

    /// Removes a device (revocation) and saves. Returns whether it existed.
    /// Callers must also close live sessions of that device.
    pub fn remove(&mut self, fp: &Fingerprint) -> Result<bool, StoreError> {
        let before = self.devices.len();
        self.devices.retain(|d| d.fingerprint != *fp);
        let removed = self.devices.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    pub fn save(&self) -> Result<(), StoreError> {
        let io = |e| StoreError::Io {
            path: self.path.clone(),
            source: e,
        };
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).map_err(io)?;
        }
        let body = serde_json::to_vec_pretty(&FileFormat {
            version: 1,
            devices: self.devices.clone(),
        })
        .expect("serialising plain data cannot fail");
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, body).map_err(io)?;
        fs::rename(&tmp, &self.path).map_err(io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_remove_contains_persist() {
        let dir = crate::test_util::temp_dir("devices");
        let path = dir.join("paired.json");
        let mut s = PairedDevices::load(&path).unwrap();
        assert!(s.list().is_empty());
        let a = Fingerprint([1; 32]);
        let b = Fingerprint([2; 32]);
        s.add(a, "Living room TV").unwrap();
        s.add(b, "\u{7}Bed\nroom  ").unwrap();
        s.add(a, "Renamed").unwrap();
        assert_eq!(s.list().len(), 2);
        let s2 = PairedDevices::load(&path).unwrap();
        assert!(s2.contains(&a) && s2.contains(&b));
        assert_eq!(s2.get(&a).unwrap().name, "Renamed");
        assert_eq!(s2.get(&b).unwrap().name, "Bedroom");
        let mut s2 = s2;
        assert!(s2.remove(&a).unwrap());
        assert!(!s2.remove(&a).unwrap());
        let s3 = PairedDevices::load(&path).unwrap();
        assert!(!s3.contains(&a) && s3.contains(&b));
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains(&b.to_hex()));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_corrupt_file_and_sanitizes_names() {
        let dir = crate::test_util::temp_dir("devices-bad");
        let path = dir.join("paired.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, br#"{"version":1,"devices":[{"fingerprint":"zz","name":"x","paired_at":0}]}"#)
            .unwrap();
        assert!(matches!(PairedDevices::load(&path), Err(StoreError::Parse { .. })));
        fs::write(&path, br#"{"version":2,"devices":[]}"#).unwrap();
        assert!(matches!(PairedDevices::load(&path), Err(StoreError::Version { .. })));
        assert_eq!(sanitize_name(""), "Unnamed device");
        assert_eq!(sanitize_name(&"x".repeat(500)).len(), MAX_NAME_CHARS);
        let _ = fs::remove_dir_all(dir);
    }
}
