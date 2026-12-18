//! How each browsed table was last laid out (column widths, sort), kept per
//! connection so a table opens the way it was left.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TableLayout {
    /// Column and descending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<(String, bool)>,
    /// By column name, so added or dropped columns don't shift them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub widths: BTreeMap<String, f32>,
}

/// `~/.local/share/yadbc/layout/<connection id>.toml` on Linux.
pub fn path(connection: &str) -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("layout").join(format!("{connection}.toml"))
}

/// The key of `schema.table` in the file.
pub fn key(schema: &str, table: &str) -> String {
    format!("{schema}.{table}")
}

/// Missing or unreadable files give no layouts.
pub fn load(path: &Path) -> BTreeMap<String, TableLayout> {
    std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
}

/// Changes one table's layout in the file.
pub fn update(path: &Path, key: &str, change: impl FnOnce(&mut TableLayout)) -> Result<(), String> {
    let mut all = load(path);
    let layout = all.entry(key.to_string()).or_default();
    change(layout);
    if *layout == TableLayout::default() {
        all.remove(key);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, toml::to_string(&all).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_round_trip() {
        let path = std::env::temp_dir().join(format!("yadbc-layout-{}/c.toml", std::process::id()));
        let k = key("public", "my \"odd\".table");
        assert_eq!(load(&path).get(&k), None);
        update(&path, &k, |l| l.sort = Some(("name".into(), true))).unwrap();
        update(&path, &k, |l| l.widths.insert("id".into(), 80.5).map_or((), |_| ())).unwrap();
        update(&path, "main.other", |l| l.sort = Some(("x".into(), false))).unwrap();
        let all = load(&path);
        assert_eq!(all[&k], TableLayout { sort: Some(("name".into(), true)), widths: BTreeMap::from([("id".into(), 80.5)]) });
        // Back to the defaults: the entry goes.
        update(&path, "main.other", |l| l.sort = None).unwrap();
        assert!(!load(&path).contains_key("main.other"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
