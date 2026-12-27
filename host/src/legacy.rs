//! One-time migration from the project's former names ("GameStreaming", renamed to Veyra and then
//! to Veylith on 2026-12-18): the data folder (host identity, pairings, library, settings, display recovery)
//! and the per-user autostart entry. Runs at every start; does nothing once migrated.

use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW};
use windows::core::{HSTRING, w};

/// Former names, newest first (data folder name = Run value name).
const OLD_NAMES: [&str; 2] = ["Veyra", "GameStreaming"];

/// Moves the newest existing old data folder (`%LOCALAPPDATA%\\Veyra`, else `...\\GameStreaming`) into
/// the current one: each entry moves unless the current folder already has it (a session may have
/// created the current folder for display recovery before the migration ran). The old folder is
/// removed when it ends up empty. Returns a line to log (logging is not set up yet when this runs).
pub fn migrate_data_dir(new_dir: &std::path::Path) -> Option<String> {
    let parent = new_dir.parent()?;
    let old = OLD_NAMES.iter().map(|n| parent.join(n)).find(|p| p.is_dir())?;
    if let Err(e) = std::fs::create_dir_all(new_dir) {
        return Some(format!("could not create {}: {e}", new_dir.display()));
    }
    let (mut moved, mut kept, mut failed) = (0, 0, Vec::new());
    for entry in std::fs::read_dir(&old).ok()?.flatten() {
        let to = new_dir.join(entry.file_name());
        if to.exists() {
            kept += 1;
        } else if let Err(e) = std::fs::rename(entry.path(), &to) {
            failed.push(format!("{}: {e}", entry.file_name().to_string_lossy()));
        } else {
            moved += 1;
        }
    }
    let removed = std::fs::remove_dir(&old).is_ok();
    Some(format!(
        "migrated data folder {} -> {}: {moved} moved, {kept} already present{}{}",
        old.display(),
        new_dir.display(),
        if removed { ", old folder removed" } else { "" },
        if failed.is_empty() { String::new() } else { format!(", failed: {}", failed.join("; ")) }
    ))
}

/// Replaces an old Run value with the current one (pointing at this executable) if one exists,
/// i.e. autostart was on before a rename.
pub fn migrate_autostart() {
    let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    for name in OLD_NAMES {
        let old = HSTRING::from(name);
        let mut size = 0u32;
        let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key, &old, RRF_RT_REG_SZ, None, None, Some(&mut size)) };
        if r == ERROR_FILE_NOT_FOUND || r.is_err() {
            continue;
        }
        match crate::autostart::enable() {
            Ok(cmd) => {
                let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key, &old) };
                tracing::info!(%cmd, old = name, "migrated autostart entry from an old name");
            }
            Err(e) => tracing::warn!("could not migrate the autostart entry: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn merges_into_an_existing_folder() {
        let base = std::env::temp_dir().join(format!("veylith-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (old, new) = (base.join("Veyra"), base.join("Veylith"));
        std::fs::create_dir_all(old.join("identity")).unwrap();
        std::fs::write(old.join("paired.json"), "[]").unwrap();
        std::fs::write(old.join("settings.json"), "old").unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("settings.json"), "new").unwrap();
        let line = super::migrate_data_dir(&new).unwrap();
        assert!(line.contains("2 moved, 1 already present"), "{line}");
        assert!(new.join("identity").is_dir() && new.join("paired.json").is_file());
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), "new");
        assert!(old.is_dir()); // still holds the old settings.json
        std::fs::remove_dir_all(&base).unwrap();
    }
}
