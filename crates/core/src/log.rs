//! Logs a person can read back in Settings: one line an entry, the time first.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::private;

/// `~/.local/share/yadbc/logs/<name>.log` on Linux; the platform's data dir elsewhere.
pub fn path(name: &str) -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("logs").join(format!("{name}.log"))
}

/// Past this size the log moves to `<name>.log.1`, replacing the one before.
const MAX_BYTES: u64 = 1 << 20;

/// Appends `text` at `time` (seconds since the Unix epoch). Line breaks in it
/// become spaces, so an entry stays one line.
pub fn append(path: &Path, time: u64, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        std::fs::rename(path, path.with_extension("log.1"))?;
    }
    private::restrict(&path.with_extension("log.1"))?;
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut file = private::open(std::fs::OpenOptions::new().create(true).append(true), path)?;
    // One write: the app and each client's server append to the same file.
    file.write_all(format!("{time}\t{text}\n").as_bytes())
}

/// Makes a log that's already there readable by its owner only, without
/// waiting for its next entry.
///
/// # Errors
/// When the permissions can't be changed.
pub fn make_private(path: &Path) -> io::Result<()> {
    private::restrict(path)?;
    private::restrict(&path.with_extension("log.1"))
}

/// The last `n` entries, newest first: (time, text). A missing log has none.
pub fn tail(path: &Path, n: usize) -> Vec<(u64, String)> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .rev()
        .filter_map(|line| {
            let (time, text) = line.split_once('\t')?;
            Some((time.parse().ok()?, text.to_string()))
        })
        .take(n)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_one_line_an_entry_and_reads_newest_first() {
        let dir = std::env::temp_dir().join(format!("yadbc-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("app.log");
        assert!(tail(&path, 5).is_empty());
        append(&path, 1, "first").unwrap();
        append(&path, 2, "second\nwith  a break").unwrap();
        append(&path, 3, "third").unwrap();
        assert_eq!(tail(&path, 2), [(3, "third".to_string()), (2, "second with a break".to_string())]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_a_log_old_ones_too() {
        let dir = std::env::temp_dir().join(format!("yadbc-log-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (path, rolled) = (dir.join("mcp.log"), dir.join("mcp.log.1"));
        append(&path, 1, "new").unwrap();
        private::assert_private(&path);
        std::fs::write(&rolled, "older").unwrap();
        private::expose(&path);
        private::expose(&rolled);
        append(&path, 2, "again").unwrap();
        private::assert_private(&path);
        private::assert_private(&rolled);
        private::expose(&path);
        private::expose(&rolled);
        make_private(&path).unwrap();
        private::assert_private(&path);
        private::assert_private(&rolled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn moves_a_full_log_aside() {
        let dir = std::env::temp_dir().join(format!("yadbc-log-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("app.log");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "x".repeat(MAX_BYTES as usize + 1)).unwrap();
        append(&path, 9, "fresh").unwrap();
        assert_eq!(tail(&path, 5), [(9, "fresh".to_string())]);
        assert!(dir.join("app.log.1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
