//! App preferences in `~/.config/yadbc/settings.toml`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// A theme name; `None` follows the system's light or dark appearance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Vim keys in the SQL editor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vim: bool,
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc")
}

pub fn default_path() -> PathBuf {
    config_dir().join("settings.toml")
}

/// A missing or unreadable file gives the defaults.
pub fn load(path: &Path) -> Settings {
    std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, toml::to_string(settings).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let path = std::env::temp_dir().join(format!("yadbc-settings-{}/settings.toml", std::process::id()));
        assert_eq!(load(&path), Settings::default());
        let settings = Settings { theme: Some("Catppuccin Mocha".into()), vim: true };
        save(&path, &settings).unwrap();
        assert_eq!(load(&path), settings);
        save(&path, &Settings::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
