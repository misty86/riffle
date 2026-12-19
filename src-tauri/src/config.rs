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
