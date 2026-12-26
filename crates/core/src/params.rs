//! Values for `:name` query parameters, kept per connection between runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::private;

/// `~/.local/share/yadbc/params/<connection id>.toml` on Linux.
pub fn path(connection: &str) -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("params").join(format!("{connection}.toml"))
}

/// Missing or unreadable files give no values.
pub fn load(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(path: &Path, values: &BTreeMap<String, String>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = toml::to_string(values).map_err(|e| e.to_string())?;
    private::write(path, text.as_bytes()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip() {
        let path = std::env::temp_dir().join(format!("yadbc-params-{}/c.toml", std::process::id()));
        assert!(load(&path).is_empty());
        let values = BTreeMap::from([("category".to_string(), "'magnets'".to_string()), ("é".to_string(), "\"x\"\n".to_string())]);
        save(&path, &values).unwrap();
        assert_eq!(load(&path), values);
        #[cfg(unix)]
        private::assert_private(&path);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
