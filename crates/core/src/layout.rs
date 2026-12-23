//! How each browsed table was last laid out (columns, widths, sort), kept per
//! connection so a table opens the way it was left.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TableLayout {
    /// Column and descending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<(String, bool)>,
    /// Names of the columns kept in view on the left, in that order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden: Vec<String>,
    /// By column name, so added or dropped columns don't shift them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub widths: BTreeMap<String, f32>,
}

/// `~/.local/share/yadbc/layout/<connection id>.toml` on Linux.
pub fn path(connection: &str) -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("layout").join(format!("{connection}.toml"))
}

/// The key of `schema.table` in the file. A schema with a dot in its name is
/// quoted, or two tables could share a key.
pub fn key(schema: &str, table: &str) -> String {
    if schema.contains('.') { format!("{schema:?}.{table}") } else { format!("{schema}.{table}") }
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
    fn no_two_tables_share_a_key() {
        assert_eq!(key("public", "orders"), "public.orders");
        assert_ne!(key("a.b", "c"), key("a", "b.c"));
    }

    #[test]
    fn layouts_round_trip() {
        let path = std::env::temp_dir().join(format!("yadbc-layout-{}/c.toml", std::process::id()));
        let k = key("public", "my \"odd\".table");
        assert_eq!(load(&path).get(&k), None);
        update(&path, &k, |l| l.sort = Some(("name".into(), true))).unwrap();
        update(&path, &k, |l| l.widths.insert("id".into(), 80.5).map_or((), |_| ())).unwrap();
        update(&path, "main.other", |l| l.sort = Some(("x".into(), false))).unwrap();
        let all = load(&path);
        assert_eq!(all[&k], TableLayout { sort: Some(("name".into(), true)), widths: BTreeMap::from([("id".into(), 80.5)]), ..TableLayout::default() });
        // Back to the defaults: the entry goes.
        update(&path, "main.other", |l| l.sort = None).unwrap();
        assert!(!load(&path).contains_key("main.other"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn files_from_before_pinned_and_hidden_columns_still_load() {
        let path = std::env::temp_dir().join(format!("yadbc-old-layout-{}/c.toml", std::process::id()));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[\"public.orders\"]\nsort = [\"id\", true]\n\n[\"public.orders\".widths]\nid = 80.5\n").unwrap();
        let old = TableLayout { sort: Some(("id".into(), true)), widths: BTreeMap::from([("id".into(), 80.5)]), ..TableLayout::default() };
        assert_eq!(load(&path)["public.orders"], old);
        update(&path, "public.orders", |l| (l.pinned, l.hidden) = (vec!["id".into()], vec!["note".into(), "a.b".into()])).unwrap();
        let new = TableLayout { pinned: vec!["id".into()], hidden: vec!["note".into(), "a.b".into()], ..old };
        assert_eq!(load(&path)["public.orders"], new);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
