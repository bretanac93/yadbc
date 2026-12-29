//! App preferences in `~/.config/yadbc/settings.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// A theme name; `None` follows the system's light or dark appearance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Vim keys in the SQL editor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub vim: bool,
    /// What AI agents may run through the MCP server.
    #[serde(default, skip_serializing_if = "Guard::is_default", deserialize_with = "Guard::read")]
    pub agents: Guard,
    /// Independent overrides for the three text surfaces.
    #[serde(default, skip_serializing_if = "Fonts::is_default", deserialize_with = "Fonts::read")]
    pub fonts: Fonts,
    /// Look for a new release at start and once a day.
    #[serde(default = "yes", skip_serializing_if = "Clone::clone")]
    pub check_updates: bool,
    /// Keys changed from their defaults, by command; an empty one removes the key.
    /// The app checks them, as it knows the commands.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "read_shortcuts")]
    pub shortcuts: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { theme: None, vim: false, agents: Guard::default(), fonts: Fonts::default(), check_updates: true, shortcuts: BTreeMap::new() }
    }
}

fn yes() -> bool {
    true
}

// As with fonts: a bad entry costs only itself.
fn read_shortcuts<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    let table: toml::Table = toml::Value::deserialize(d)?.try_into().unwrap_or_default();
    Ok(table.into_iter().filter_map(|(command, keys)| Some((command, keys.as_str()?.to_string()))).collect())
}

/// User overrides. Missing choices follow the application or theme.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fonts {
    pub ui: FontChoice,
    pub editor: FontChoice,
    pub table: FontChoice,
    /// Glyph antialiasing across the entire app.
    pub rendering: TextRendering,
}

/// Subpixel rendering is a preference, subject to renderer support.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextRendering {
    Grayscale,
    Subpixel,
    #[default]
    #[serde(other)]
    System,
}

/// An installed font family and a size in logical pixels, chosen independently.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FontChoice {
    pub family: Option<String>,
    pub size: Option<u8>,
}

impl Fonts {
    /// Keep interface text within the fixed-height toolbars.
    pub const UI_SIZES: std::ops::RangeInclusive<u8> = 10..=20;
    /// Editor and results rows grow with their text.
    pub const DATA_SIZES: std::ops::RangeInclusive<u8> = 10..=32;


    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    // A bad font entry must not reset unrelated settings such as agent permissions.
    fn read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = toml::Value::deserialize(d)?;
        let mut fonts: Self = value.try_into().unwrap_or_default();
        fonts.ui.validate(Self::UI_SIZES);
        fonts.editor.validate(Self::DATA_SIZES);
        fonts.table.validate(Self::DATA_SIZES);
        Ok(fonts)
    }
}

impl FontChoice {
    fn validate(&mut self, sizes: std::ops::RangeInclusive<u8>) {
        self.size = self.size.filter(|s| sizes.contains(s));
        self.family = self.family.take().filter(|s| !s.trim().is_empty());
    }
}

/// What AI agents may run through the MCP server, on the connections that
/// don't say themselves: see [`crate::access::resolve`].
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

    // A value this version doesn't know must not grant what the default does.
    fn read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(toml::Value::deserialize(d)?.try_into().unwrap_or(Guard::Strict))
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc")
}

pub fn default_path() -> PathBuf {
    config_dir().join("settings.toml")
}

/// A missing file gives the defaults. So does an unreadable one, except that
/// agents run nothing: it may have said so.
pub fn load(path: &Path) -> Settings {
    let unreadable = || Settings { agents: Guard::Strict, ..Settings::default() };
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|_| unreadable()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(_) => unreadable(),
    }
}

/// Replaces the file whole: the MCP server may read it meanwhile, and half a
/// file could grant agents what the whole one doesn't.
pub fn save(path: &Path, settings: &Settings) -> Result<(), String> {
    crate::connections::replace_file(path, &toml::to_string(settings).map_err(|e| e.to_string())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_defaults_and_invalid_overrides_keep_agent_permissions() {
        for extra in ["", "[fonts.ui]\nsize = 99", "[fonts.table]\nsize = 'large'", "[fonts.editor]\nfamily = ' '"] {
            let prefs: Settings = toml::from_str(&format!("agents = 'strict'\n{extra}")).unwrap();
            assert_eq!(prefs.agents, Guard::Strict);
            assert_eq!(prefs.fonts, Fonts::default());
        }
    }

    #[test]
    fn a_bad_shortcut_costs_only_itself() {
        let read = |text: &str| toml::from_str::<Settings>(&format!("agents = 'strict'\n{text}")).unwrap();
        let prefs = read("[shortcuts]\nNewTab = 'ctrl-n'\nCloseTab = 4\nRunAll = ''");
        assert_eq!(prefs.agents, Guard::Strict);
        assert_eq!(prefs.shortcuts, BTreeMap::from([("NewTab".into(), "ctrl-n".into()), ("RunAll".into(), String::new())]));
        assert_eq!(read("shortcuts = 'none'"), Settings { agents: Guard::Strict, ..Settings::default() });
    }

    #[test]
    fn text_rendering_defaults_with_older_settings_and_preserves_fonts() {
        for (entry, expected) in [
            ("rendering = 'unknown'", TextRendering::System),
            ("rendering = 'subpixel'", TextRendering::Subpixel),
        ] {
            let prefs: Settings = toml::from_str(&format!("[fonts]\n{entry}\n[fonts.editor]\nsize = 18")).unwrap();
            assert_eq!(prefs.fonts.rendering, expected);
            assert_eq!(prefs.fonts.editor.size, Some(18));
        }
    }

    #[test]
    fn unreadable_agent_permissions_run_nothing() {
        let dir = std::env::temp_dir().join(format!("yadbc-settings-agents-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.toml");
        for (text, agents, vim) in [
            ("vim = true\n", Guard::Reads, true),
            ("vim = true\nagents = \"disabled\"\n", Guard::Strict, true),
            ("vim = true\nagents = 1\n", Guard::Strict, true),
            ("agents = \"strict\"\nvim = ", Guard::Strict, false),
        ] {
            std::fs::write(&path, text).unwrap();
            let prefs = load(&path);
            assert_eq!((prefs.agents, prefs.vim), (agents, vim), "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reader_never_meets_half_a_save() {
        let dir = std::env::temp_dir().join(format!("yadbc-settings-race-{}", std::process::id()));
        let path = dir.join("settings.toml");
        let settings = Settings { agents: Guard::Strict, ..Settings::default() };
        save(&path, &settings).unwrap();
        std::thread::scope(|s| {
            let write = || (0..200).for_each(|_| save(&path, &settings).unwrap());
            let writers = [s.spawn(write), s.spawn(write)];
            while !writers.iter().all(|w| w.is_finished()) {
                // The file itself: `load` would also say Strict for a torn one.
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "agents = \"strict\"\n");
            }
        });
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary files left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_round_trip() {
        let path = std::env::temp_dir().join(format!("yadbc-settings-{}/settings.toml", std::process::id()));
        assert_eq!(load(&path), Settings::default());
        let settings = Settings {
            theme: Some("Catppuccin Mocha".into()),
            vim: true,
            agents: Guard::Strict,
            fonts: Fonts {
                rendering: TextRendering::Grayscale,
                ui: FontChoice { family: Some("Inter".into()), size: Some(17) },
                editor: FontChoice { family: Some("Fira Code".into()), size: Some(14) },
                table: FontChoice { family: None, size: Some(12) },
            },
            check_updates: false,
            shortcuts: BTreeMap::from([("FormatSql".into(), "ctrl-alt-l".into()), ("NewTab".into(), String::new())]),
        };
        save(&path, &settings).unwrap();
        assert_eq!(load(&path), settings);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("agents = \"strict\"") && text.contains("check_updates = false"), "{text}");
        save(&path, &Settings::default()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
