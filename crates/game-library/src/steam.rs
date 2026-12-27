//! Steam discovery from local files only (no network, no Steam API key):
//! `steamapps/libraryfolders.vdf` → library paths; `appmanifest_<id>.acf` →
//! installed apps; `appcache/librarycache/<id>/**` → artwork.

use std::path::{Path, PathBuf};

use crate::vdf;
use crate::{Artwork, Game, LaunchSpec};

/// Name fragments of non-game apps (Steam has no "type" in app manifests;
/// the binary appinfo.vdf would, but is not worth parsing for this).
const NON_GAME_MARKERS: &[&str] = &[
    "redistributable", "steamvr", "dedicated server", " server", " tools", "sdk", "soundpad", "proton", "steam linux runtime",
];

pub fn is_probably_not_a_game(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    NON_GAME_MARKERS.iter().any(|m| n.contains(m) || n.ends_with(m.trim()))
}

pub fn library_paths(steam_root: &Path) -> Result<Vec<PathBuf>, String> {
    let file = steam_root.join("steamapps").join("libraryfolders.vdf");
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let root = vdf::parse(&text)?;
    let lf = root.obj("libraryfolders").ok_or("no libraryfolders block")?;
    let mut paths: Vec<PathBuf> = lf
        .entries()
        .filter_map(|(_, v)| match v {
            vdf::Value::Obj(o) => o.str("path").map(PathBuf::from),
            _ => None,
        })
        .collect();
    if paths.is_empty() {
        paths.push(steam_root.to_path_buf());
    }
    Ok(paths)
}

/// Parses one appmanifest; None if not a fully installed game.
pub fn parse_manifest(text: &str, library: &Path, steam_root: &Path) -> Option<Game> {
    let root = vdf::parse(text).ok()?;
    let st = root.obj("AppState")?;
    let appid = st.str("appid")?;
    let name = st.str("name")?.to_string();
    let installdir = st.str("installdir")?;
    // StateFlags bit 2 (value 4) = fully installed.
    let flags: u32 = st.str("StateFlags").and_then(|s| s.parse().ok()).unwrap_or(0);
    if flags & 4 == 0 || is_probably_not_a_game(&name) {
        return None;
    }
    let install_dir = library.join("steamapps").join("common").join(installdir);
    let steam_exe = steam_root.join("steam.exe");
    Some(Game {
        id: format!("steam:{appid}"),
        title: name,
        source: "steam".into(),
        launch: LaunchSpec {
            // Steam forwards -applaunch to the running client; the game is
            // then started by Steam, outside our process tree.
            exe: steam_exe,
            args: vec!["-applaunch".into(), appid.into()],
            workdir: None,
            match_prefix: Some(install_dir.to_string_lossy().into_owned()),
        },
        artwork: artwork(steam_root, appid),
        install_dir: Some(install_dir),
        last_played: st.str("LastPlayed").and_then(|s| s.parse().ok()).filter(|&t| t > 0),
        size_on_disk: st.str("SizeOnDisk").and_then(|s| s.parse().ok()),
    })
}

/// Finds artwork in the local cache; files may sit in hashed subfolders.
pub fn artwork(steam_root: &Path, appid: &str) -> Artwork {
    let dir = steam_root.join("appcache").join("librarycache").join(appid);
    let mut files = Vec::new();
    collect_files(&dir, 2, &mut files);
    let find = |names: &[&str]| {
        names.iter().find_map(|n| files.iter().find(|p| p.file_name().is_some_and(|f| f.eq_ignore_ascii_case(n))).cloned())
    };
    Artwork {
        cover: find(&["library_600x900.jpg", "library_capsule.jpg", "library_600x900_2x.jpg"]),
        hero: find(&["library_hero.jpg"]),
        logo: find(&["logo.png"]),
        header: find(&["header.jpg", "library_header.jpg"]),
    }
}

fn collect_files(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth > 0 {
                collect_files(&p, depth - 1, out);
            }
        } else {
            out.push(p);
        }
    }
}

pub fn discover(steam_root: &Path) -> Result<Vec<Game>, String> {
    let mut games = Vec::new();
    for lib in library_paths(steam_root)? {
        let Ok(rd) = std::fs::read_dir(lib.join("steamapps")) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if !(name.starts_with("appmanifest_") && name.ends_with(".acf")) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(e.path())
                && let Some(g) = parse_manifest(&text, &lib, steam_root)
            {
                games.push(g);
            }
        }
    }
    Ok(games)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#""AppState"
{
	"appid"		"1963610"
	"name"		"Road to Vostok"
	"StateFlags"		"4"
	"installdir"		"Road to Vostok"
	"LastPlayed"		"1765900000"
	"SizeOnDisk"		"12345"
}"#;

    #[test]
    fn manifest_to_game() {
        let g = parse_manifest(MANIFEST, Path::new(r"D:\SteamLibrary"), Path::new(r"C:\Steam")).unwrap();
        assert_eq!(g.id, "steam:1963610");
        assert_eq!(g.title, "Road to Vostok");
        assert_eq!(g.launch.args, vec!["-applaunch", "1963610"]);
        assert_eq!(g.launch.exe, PathBuf::from(r"C:\Steam\steam.exe"));
        assert_eq!(g.launch.match_prefix.as_deref(), Some(r"D:\SteamLibrary\steamapps\common\Road to Vostok"));
        assert_eq!(g.last_played, Some(1765900000));
    }

    #[test]
    fn skips_tools_and_partial_installs() {
        let partial = MANIFEST.replace(r#""StateFlags"		"4""#, r#""StateFlags"		"1026""#);
        assert!(parse_manifest(&partial, Path::new("D:"), Path::new("C:")).is_none());
        for n in ["Steamworks Common Redistributables", "SteamVR", "DayZ Tools", "DayZ Server", "Soundpad"] {
            assert!(is_probably_not_a_game(n), "{n}");
        }
        for n in ["DayZ", "Counter-Strike 2", "Road to Vostok", "Microsoft Flight Simulator 2024"] {
            assert!(!is_probably_not_a_game(n), "{n}");
        }
    }
}
