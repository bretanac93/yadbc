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
    /// What AI agents may run through the MCP server.
    #[serde(default, skip_serializing_if = "Guard::is_default")]
    pub agents: Guard,
}

/// What AI agents may run through the MCP server. A connection marked
/// read-only refuses writes whatever this says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Guard {
    /// Nothing runs: all SQL is appended to the scratchpad for the person to run.
    Strict,
    /// Reads run, in a read-only transaction; writes go to the scratchpad.
    #[default]
    #[serde(rename = "default")]
    Reads,
    /// Anything runs, writes included. Meant for local, disposable databases.
    Off,
}

impl Guard {
    fn is_default(&self) -> bool {
        *self == Guard::default()
    }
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
        let settings = Settings { theme: Some("Catppuccin Mocha".into()), vim: true, agents: Guard::Strict };
        save(&path, &settings).unwrap();
        assert_eq!(load(&path), settings);
        assert!(std::fs::read_to_string(&path).unwrap().contains("agents = \"strict\""));
        save(&path, &Settings::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
