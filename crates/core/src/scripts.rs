//! Scratch files: each query tab's SQL lives in a `.sql` file, one folder per connection.

use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// `~/.local/share/yadbc/scripts/<connection id>` on Linux.
pub fn dir(connection: &str) -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("scripts").join(connection)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Script {
    pub path: PathBuf,
    /// The file name without `.sql`.
    pub name: String,
    /// Seconds since the Unix epoch.
    pub modified: u64,
}

pub fn name(path: &Path) -> String {
    path.file_stem().map_or_else(String::new, |s| s.to_string_lossy().into_owned())
}

/// The folder's scripts, most recently changed first.
pub fn list(dir: &Path) -> io::Result<Vec<Script>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        r => r?,
    };
    let mut scripts: Vec<Script> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "sql"))
        .map(|path| {
            let modified = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            Script { name: name(&path), path, modified }
        })
        .collect();
    scripts.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.name.cmp(&b.name)));
    Ok(scripts)
}

/// Creates the next free `Script-N.sql`, empty.
pub fn create(dir: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let taken = list(dir)?
        .iter()
        .filter_map(|s| s.name.strip_prefix("Script-")?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    for n in taken + 1.. {
        let path = dir.join(format!("Script-{n}.sql"));
        // create_new: never clobbers a file that appeared meanwhile.
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

/// Renames a script within its folder; refuses names that would leave it or replace another.
pub fn rename(path: &Path, to: &str) -> Result<PathBuf, String> {
    let to = to.trim().trim_end_matches(".sql").trim();
    if to.is_empty() || to.starts_with('.') || to.contains(['/', '\\', '\0']) {
        return Err("Use a name without slashes.".into());
    }
    let new = path.with_file_name(format!("{to}.sql"));
    if new == path {
        return Ok(new);
    }
    if new.exists() {
        return Err(format!("“{to}” already exists."));
    }
    std::fs::rename(path, &new).map_err(|e| e.to_string())?;
    Ok(new)
}

const OPEN: &str = ".open";

/// The scripts that had tabs, in tab order, so reconnecting reopens them.
pub fn open_tabs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(dir.join(OPEN))
        .unwrap_or_default()
        .lines()
        .map(|name| dir.join(name))
        .filter(|p| p.is_file())
        .collect()
}

pub fn set_open_tabs(dir: &Path, paths: &[PathBuf]) -> io::Result<()> {
    let names: Vec<String> = paths.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect();
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(OPEN), names.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_created_listed_renamed_and_reopened() {
        let dir = std::env::temp_dir().join(format!("yadbc-scripts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(list(&dir).unwrap(), vec![]);
        let one = create(&dir).unwrap();
        let two = create(&dir).unwrap();
        assert_eq!((name(&one).as_str(), name(&two).as_str()), ("Script-1", "Script-2"));
        std::fs::write(&two, "select 2").unwrap();
        let renamed = rename(&two, " daily report.sql ").unwrap();
        assert_eq!(name(&renamed), "daily report");
        assert_eq!(std::fs::read_to_string(&renamed).unwrap(), "select 2");
        assert!(rename(&one, "daily report").is_err());
        assert!(rename(&one, "../escape").is_err());
        assert!(rename(&one, ".open").is_err());
        assert_eq!(name(&create(&dir).unwrap()), "Script-2"); // freed by the rename
        let mut names: Vec<_> = list(&dir).unwrap().into_iter().map(|s| s.name).collect();
        names.sort();
        assert_eq!(names, ["Script-1", "Script-2", "daily report"]);
        set_open_tabs(&dir, &[renamed.clone(), dir.join("gone.sql"), one.clone()]).unwrap();
        assert_eq!(open_tabs(&dir), [renamed, one]); // missing files are skipped
        let _ = std::fs::remove_dir_all(&dir);
    }
}
