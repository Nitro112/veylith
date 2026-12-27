//! Game library: discovers installed games and describes how to launch them.
//!
//! Sources: Steam (library folders + app manifests + local artwork cache)
//! and manual entries from `library.json`. Launch specs are argument
//! vectors, never shell strings, and are only ever created on the host
//! (SECURITY.md: clients launch by entry id).

pub mod steam;
pub mod vdf;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How to start a game and how to recognise its process afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchSpec {
    pub exe: PathBuf,
    pub args: Vec<String>,
    /// Working directory (None = exe's directory).
    pub workdir: Option<PathBuf>,
    /// Image path prefix (usually the install dir) of the real game process,
    /// for launchers that start it outside our process tree.
    pub match_prefix: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artwork {
    /// Portrait cover (600×900 or similar).
    pub cover: Option<PathBuf>,
    /// Wide background.
    pub hero: Option<PathBuf>,
    pub logo: Option<PathBuf>,
    /// Landscape header (460×215 or similar).
    pub header: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Game {
    /// Stable id, e.g. `steam:1963610` or `manual:my-game`.
    pub id: String,
    pub title: String,
    pub source: String,
    pub install_dir: Option<PathBuf>,
    pub launch: LaunchSpec,
    pub artwork: Artwork,
    /// Unix seconds, if known.
    pub last_played: Option<u64>,
    /// Bytes on disk, if known.
    pub size_on_disk: Option<u64>,
}

/// Manual entry as stored in `library.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualEntry {
    pub id: String,
    pub title: String,
    pub exe: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub workdir: Option<PathBuf>,
    #[serde(default)]
    pub match_prefix: Option<String>,
    #[serde(default)]
    pub cover: Option<PathBuf>,
    #[serde(default)]
    pub hero: Option<PathBuf>,
    #[serde(default)]
    pub logo: Option<PathBuf>,
}

/// User changes to a discovered (Steam, built-in) entry; unset fields keep the discovered value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hero: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<PathBuf>,
}

impl GameOverride {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// User-editable library configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryConfig {
    #[serde(default)]
    pub manual: Vec<ManualEntry>,
    /// Ids to hide (e.g. tools the heuristics did not catch).
    #[serde(default)]
    pub hidden: Vec<String>,
    /// Per-game changes to discovered entries, by game id.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub overrides: std::collections::BTreeMap<String, GameOverride>,
}

impl LibraryConfig {
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| {
                tracing::warn!(path = %path.display(), "ignoring unreadable library config: {e}");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Writes the config atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }

    /// Applies the user's override for `g` (title, artwork), if any.
    pub fn apply_override(&self, g: &mut Game) {
        let Some(o) = self.overrides.get(&g.id) else { return };
        if let Some(t) = o.title.as_ref().filter(|t| !t.trim().is_empty()) {
            g.title = t.trim().to_string();
        }
        if o.cover.is_some() {
            g.artwork.cover = o.cover.clone();
        }
        if o.hero.is_some() {
            g.artwork.hero = o.hero.clone();
        }
        if o.logo.is_some() {
            g.artwork.logo = o.logo.clone();
        }
    }

    /// A manual-entry id derived from `title` that is not used yet.
    pub fn new_manual_id(&self, title: &str) -> String {
        let base: String = title
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
            .collect::<String>()
            .split('-')
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let base = if base.is_empty() { "game".to_string() } else { base };
        let mut id = base.clone();
        let mut n = 2;
        while self.manual.iter().any(|m| m.id == id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        id
    }
}

/// Discovers all games. `steam_root` None = locate via the registry path
/// passed by the caller or skip Steam.
pub fn discover(steam_root: Option<&Path>, config: &LibraryConfig) -> Vec<Game> {
    let mut games = discover_all(steam_root, config);
    games.retain(|g| !config.hidden.contains(&g.id));
    games
}

/// Like [`discover`] but including hidden entries (for library management UIs).
pub fn discover_all(steam_root: Option<&Path>, config: &LibraryConfig) -> Vec<Game> {
    let mut games = Vec::new();
    if let Some(root) = steam_root {
        match steam::discover(root) {
            Ok(g) => games.extend(g),
            Err(e) => tracing::warn!("Steam discovery failed: {e}"),
        }
    }
    for m in &config.manual {
        games.push(Game {
            id: format!("manual:{}", m.id),
            title: m.title.clone(),
            source: "manual".into(),
            install_dir: m.exe.parent().map(Path::to_path_buf),
            launch: LaunchSpec {
                exe: m.exe.clone(),
                args: m.args.clone(),
                workdir: m.workdir.clone(),
                match_prefix: m.match_prefix.clone(),
            },
            artwork: Artwork { cover: m.cover.clone(), hero: m.hero.clone(), logo: m.logo.clone(), ..Default::default() },
            last_played: None,
            size_on_disk: None,
        });
    }
    for g in &mut games {
        config.apply_override(g);
    }
    games.sort_by(|a, b| b.last_played.cmp(&a.last_played).then_with(|| a.title.cmp(&b.title)));
    games
}

impl Game {
    /// Short version tag of the artwork (paths, sizes, modification times): changes when the user
    /// picks another image or the file is replaced, so clients can key their artwork caches on it.
    pub fn art_rev(&self) -> String {
        // FNV-1a 64
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut feed = |b: &[u8]| {
            for &x in b {
                h ^= x as u64;
                h = h.wrapping_mul(0x100_0000_01b3);
            }
        };
        let a = &self.artwork;
        for p in [&a.cover, &a.hero, &a.logo, &a.header] {
            match p {
                None => feed(b"-"),
                Some(p) => {
                    feed(p.as_os_str().as_encoded_bytes());
                    if let Ok(m) = std::fs::metadata(p) {
                        feed(&m.len().to_le_bytes());
                        let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
                        feed(&t.map_or(0, |d| d.as_secs()).to_le_bytes());
                    }
                }
            }
            feed(b"|");
        }
        format!("{:08x}", h as u32)
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn manual_ids_and_save_round_trip() {
        let mut c = LibraryConfig::default();
        assert_eq!(c.new_manual_id("Silent Hill f!"), "silent-hill-f");
        c.manual.push(ManualEntry {
            id: "silent-hill-f".into(),
            title: "Silent Hill f".into(),
            exe: "C:\\Games\\SHf\\shf.exe".into(),
            args: vec![],
            workdir: None,
            match_prefix: None,
            cover: None,
            hero: None,
            logo: None,
        });
        assert_eq!(c.new_manual_id("Silent Hill f"), "silent-hill-f-2");
        assert_eq!(c.new_manual_id("???"), "game");
        let p = std::env::temp_dir().join(format!("gs-lib-{}.json", std::process::id()));
        c.hidden.push("steam:1".into());
        c.save(&p).unwrap();
        let back = LibraryConfig::load(&p);
        assert_eq!(back.manual.len(), 1);
        assert_eq!(back.hidden, vec!["steam:1".to_string()]);
        let all = discover_all(None, &back);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "manual:silent-hill-f");
        assert!(discover(None, &LibraryConfig { hidden: vec!["manual:silent-hill-f".into()], ..back.clone() }).is_empty());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn overrides_change_title_and_art() {
        let mut c = LibraryConfig::default();
        c.overrides.insert("steam:250820".into(), GameOverride { title: Some(" SteamVR ".into()), cover: Some("C:\\a.png".into()), ..Default::default() });
        let mut g = Game {
            id: "steam:250820".into(),
            title: "appid_250820".into(),
            source: "steam".into(),
            install_dir: None,
            launch: LaunchSpec { exe: "steam.exe".into(), args: vec![], workdir: None, match_prefix: None },
            artwork: Artwork { hero: Some("C:\\h.jpg".into()), ..Default::default() },
            last_played: None,
            size_on_disk: None,
        };
        let before = g.art_rev();
        c.apply_override(&mut g);
        assert_eq!(g.title, "SteamVR");
        assert_eq!(g.artwork.cover.as_deref(), Some(Path::new("C:\\a.png")));
        assert_eq!(g.artwork.hero.as_deref(), Some(Path::new("C:\\h.jpg")));
        assert_ne!(before, g.art_rev());
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("hero"), "{json}");
    }
}
