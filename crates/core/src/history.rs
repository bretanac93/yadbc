//! Every statement run from the editor, per connection, in a SQLite file.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};

/// `~/.local/share/yadbc/history.db` on Linux; the platform's data dir elsewhere.
pub fn default_path() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("history.db")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub sql: String,
    /// Seconds since the Unix epoch.
    pub ran_at: u64,
    pub elapsed: Duration,
    /// Rows returned or affected; `None` when it failed or was canceled.
    pub rows: Option<u64>,
    pub error: Option<String>,
}

pub struct History {
    db: Mutex<Connection>,
}

/// Entries kept per connection; older ones are dropped as new ones arrive.
const KEEP: i64 = 10_000;

impl History {
    /// # Errors
    /// When the file can't be opened, or made its owner's only.
    pub fn open(path: &Path) -> Result<History, String> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        crate::private::database(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::connect(path).map_err(|e| e.to_string())
    }

    fn connect(path: &Path) -> rusqlite::Result<History> {
        let db = Connection::open(path)?;
        // WAL with synchronous=NORMAL: a write is a few appends, no fsync each time.
        db.execute_batch(
            "pragma journal_mode = wal;
             pragma synchronous = normal;
             create table if not exists history (
                 id integer primary key,
                 connection text not null,
                 sql text not null,
                 ran_at integer not null,
                 elapsed_ms integer not null,
                 rows integer,
                 error text
             );
             create index if not exists history_by_connection on history (connection, id);",
        )?;
        Ok(History { db: Mutex::new(db) })
    }

    pub fn record(&self, connection: &str, entry: &Entry) -> rusqlite::Result<()> {
        let db = self.db.lock().unwrap();
        db.execute(
            "insert into history (connection, sql, ran_at, elapsed_ms, rows, error) values (?1, ?2, ?3, ?4, ?5, ?6)",
            params![connection, entry.sql, entry.ran_at as i64, entry.elapsed.as_millis() as i64, entry.rows.map(|r| r as i64), entry.error],
        )?;
        db.execute(
            "delete from history where connection = ?1 and id <= (select id from history where connection = ?1 order by id desc limit 1 offset ?2)",
            params![connection, KEEP],
        )?;
        Ok(())
    }

    /// Newest first; `filter` matches anywhere in the SQL, case ignored.
    pub fn search(&self, connection: &str, filter: &str, limit: usize) -> rusqlite::Result<Vec<Entry>> {
        Ok(self.query(Some(connection), filter, limit)?.into_iter().map(|(_, e)| e).collect())
    }

    /// Like [`History::search`], over every connection: (connection id, entry).
    pub fn search_all(&self, filter: &str, limit: usize) -> rusqlite::Result<Vec<(String, Entry)>> {
        self.query(None, filter, limit)
    }

    fn query(&self, connection: Option<&str>, filter: &str, limit: usize) -> rusqlite::Result<Vec<(String, Entry)>> {
        let db = self.db.lock().unwrap();
        let pattern = format!("%{}%", filter.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
        let mut stmt = db.prepare_cached(
            "select connection, sql, ran_at, elapsed_ms, rows, error from history
             where (?1 is null or connection = ?1) and sql like ?2 escape '\\'
             order by id desc limit ?3",
        )?;
        stmt.query_map(params![connection, pattern, limit as i64], |r| {
            Ok((
                r.get(0)?,
                Entry {
                    sql: r.get(1)?,
                    ran_at: r.get::<_, i64>(2)? as u64,
                    elapsed: Duration::from_millis(r.get::<_, i64>(3)? as u64),
                    rows: r.get::<_, Option<i64>>(4)?.map(|n| n as u64),
                    error: r.get(5)?,
                },
            ))
        })?
        .collect()
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_searches_per_connection() {
        let dir = std::env::temp_dir().join(format!("yadbc-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("history.db");
        #[cfg(unix)]
        {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&path, "").unwrap();
            crate::private::expose(&path);
        }
        let h = History::open(&path).unwrap();
        let entry = |sql: &str, rows| Entry { sql: sql.into(), ran_at: now(), elapsed: Duration::from_millis(7), rows, error: None };
        h.record("a", &entry("select 1", Some(1))).unwrap();
        h.record("a", &entry("select * from users_2", Some(5))).unwrap();
        h.record("b", &entry("select * from users", Some(9))).unwrap();
        // SQL can hold passwords, and an older version let everyone read it.
        #[cfg(unix)]
        for end in ["", "-wal", "-shm"] {
            crate::private::assert_private(&dir.join(format!("history.db{end}")));
        }
        let all = h.search("a", "", 10).unwrap();
        assert_eq!(all.iter().map(|e| e.sql.as_str()).collect::<Vec<_>>(), ["select * from users_2", "select 1"]);
        assert_eq!(all[0].elapsed, Duration::from_millis(7));
        // `_` is literal, not a wildcard; case is ignored.
        assert_eq!(h.search("a", "USERS_", 10).unwrap().len(), 1);
        assert_eq!(h.search("a", "s_1", 10).unwrap().len(), 0);
        assert_eq!(h.search("b", "users", 10).unwrap()[0].rows, Some(9));
        let all: Vec<_> = h.search_all("users", 10).unwrap().into_iter().map(|(c, e)| (c, e.sql)).collect();
        assert_eq!(all, [("b".to_string(), "select * from users".to_string()), ("a".to_string(), "select * from users_2".to_string())]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
