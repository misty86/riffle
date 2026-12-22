use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Per-device settings, stored as JSON in the OS config dir
/// (%APPDATA%\com.riffle.app on Windows, ~/Library/Application Support/com.riffle.app on macOS).
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct Config {
    pub inbox: String,
    pub fav: String,
    pub trash: String,
    pub exclusive: bool,
    pub autoplay: bool,
    pub volume: f32,
    /// System-wide shortcuts that work while the window is in the background.
    pub hotkeys_enabled: bool,
    /// action ("fav", "trash", "toggle", "next", "undo") -> accelerator, e.g. "Ctrl+Alt+ArrowRight".
    pub hotkeys: BTreeMap<String, String>,
    /// "system", "dark" or "light".
    pub theme: String,
    /// Light show: "off", "breath", "aurora", "spectrum" or "snow".
    pub viz: String,
    /// Light show strength, 0.1..1.
    pub viz_intensity: f32,
    /// Random order for whatever comes next (end of track, skip, after sorting).
    pub shuffle: bool,
    /// "off", "all" (the list starts over) or "one" (the track repeats).
    pub repeat: String,
}

fn default_hotkeys() -> BTreeMap<String, String> {
    [
        ("fav", "Ctrl+Alt+ArrowRight"),
        ("trash", "Ctrl+Alt+ArrowLeft"),
        ("next", "Ctrl+Alt+ArrowDown"),
        ("toggle", "Ctrl+Alt+Space"),
        ("undo", "Ctrl+Alt+KeyZ"),
    ]
    .into_iter()
    .map(|(a, k)| (a.to_string(), k.to_string()))
    .collect()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            inbox: String::new(),
            fav: String::new(),
            trash: String::new(),
            exclusive: false,
            autoplay: true,
            volume: 1.0,
            hotkeys_enabled: true,
            hotkeys: default_hotkeys(),
            theme: "system".into(),
            viz: "breath".into(),
            viz_intensity: 0.6,
            shuffle: false,
            repeat: "off".into(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            // Tolerate a UTF-8 BOM (files hand-edited with Windows tools).
            .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(path, json).map_err(|e| e.to_string())
    }

    pub fn root(&self, kind: &str) -> Result<&str, String> {
        let p = match kind {
            "inbox" => &self.inbox,
            "fav" => &self.fav,
            "trash" => &self.trash,
            _ => return Err(format!("Неизвестная папка: {kind}")),
        };
        if p.is_empty() {
            return Err("Папка не выбрана в настройках".into());
        }
        Ok(p)
    }
}
