//! The SQLite driver.

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::thread;

use crate::Event;
use crate::check::CheckError;
use crate::mask::{self, Catalog, Known, Name, Rule, Statement};
use crate::query::{Interrupt, Query, RT, Sink};

/// Opens an existing SQLite file; never creates one. Read-only also covers
/// databases it attaches.
pub(crate) fn sqlite_open(path: &str, read_only: bool) -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let mode = if read_only { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
    rusqlite::Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX)
}

/// A SQLite database file. Each query opens its own connection.
#[derive(Clone)]
pub struct Sqlite {
    pub path: String,
    /// Opens it read-only.
    pub read_only: bool,
    masks: Arc<[Rule]>,
}

impl Sqlite {
    /// The file at `path`, writable.
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into(), read_only: false, masks: Arc::default() }
    }

    /// Fails unless the file at `path` exists and is a SQLite database.
    pub(crate) async fn open(path: &str, read_only: bool) -> Result<Self, String> {
        check_database(path).await?;
        Ok(Self { path: path.into(), read_only, masks: Arc::default() })
    }

    /// Marks the columns `rules` cover as masked in every result, here and on
    /// connections opened from this one.
    pub(crate) fn with_masks(mut self, rules: &[Rule]) -> Self {
        self.masks = rules.into();
        self
    }

    pub(crate) fn has_masks(&self) -> bool {
        !self.masks.is_empty()
    }

    pub(crate) fn query(&self, sql: String) -> Query {
        sqlite_query(self.path.clone(), sql, self.read_only, self.masks.clone())
    }

    pub(crate) fn query_read_only(&self, sql: String) -> Query {
        sqlite_query(self.path.clone(), sql, true, self.masks.clone())
    }

    pub(crate) async fn execute_atomically(&self, sql: String) -> Result<(), String> {
        execute_atomically(self.path.clone(), sql).await
    }

    pub(crate) async fn check(&self, sql: String) -> Result<(), CheckError> {
        check(self.path.clone(), sql).await
    }
}

/// Runs `sql` against the SQLite file at `path`, which must already exist.
pub fn sqlite(path: String, sql: String) -> Query {
    sqlite_query(path, sql, false, Arc::default())
}

pub(crate) fn sqlite_query(path: String, sql: String, read_only: bool, masks: Arc<[Rule]>) -> Query {
    let (mut sink, events, stop) = Sink::new();
    let conn = sqlite_open(&path, read_only);
    let interrupt = match &conn {
        Ok(c) => Interrupt::Sqlite(c.get_interrupt_handle()),
        Err(_) => Interrupt::None,
    };
    thread::spawn(move || {
        // Each statement in turn; like Postgres, each one with columns starts a new result.
        let result = (|| -> rusqlite::Result<u64> {
            use rusqlite::fallible_iterator::FallibleIterator as _;
            use rusqlite::types::ValueRef::*;
            let conn = conn?;
            let sql_read = (!masks.is_empty()).then(|| Statement::read(&sql));
            let mut seen: Option<Seen> = None;
            let mut batch = rusqlite::Batch::new(&conn, &sql);
            let (mut last, mut any_columns) = (0u64, false);
            while let Some(mut stmt) = batch.next()? {
                if sink.stopped() {
                    return Ok(0);
                }
                let n = stmt.column_count();
                if n > 0 {
                    any_columns = true;
                    // Again after a statement that changed the schema: the next one may read it.
                    if sql_read.is_some() {
                        let version = schema_version(&conn);
                        if seen.as_ref().is_none_or(|s| s.version.is_err() || s.version != version) {
                            let origins = Origins::load(&conn, &masks).map_err(|e| eprintln!("couldn't read the tables to mask, so everything is: {e}")).ok();
                            seen = Some(Seen { version, origins });
                        }
                    }
                    let origins = seen.as_ref().and_then(|s| s.origins.as_ref());
                    let masked = sql_read.as_ref().map_or_else(Vec::new, |read| {
                        let trusted = origins.is_some_and(|o| !holds_union(&read.words, &o.unions));
                        let columns: Vec<_> = stmt.columns_with_metadata().map(|c| (c.name().to_string(), origin(&c).filter(|_| trusted))).collect();
                        mask::masked(origins.map(|o| &o.known), read, &columns)
                    });
                    if !sink.columns(stmt.column_names().map(String::from).collect(), masked) {
                        return Ok(0);
                    }
                }
                let mut rows = stmt.query([])?;
                let mut count = 0u64;
                while let Some(row) = rows.next()? {
                    for i in 0..n {
                        match row.get_ref(i)? {
                            Null => sink.chunk.push(None),
                            Integer(v) => sink.chunk.push_fmt(v),
                            Real(v) => sink.chunk.push_fmt(v),
                            Text(t) => sink.chunk.push(Some(&String::from_utf8_lossy(t))),
                            Blob(b) => sink.chunk.push_fmt(format_args!("<blob {} bytes>", b.len())),
                        }
                    }
                    count += 1;
                    if !sink.row_done() {
                        return Ok(count);
                    }
                }
                if n > 0 || !any_columns {
                    last = if n == 0 { conn.changes() } else { count };
                }
            }
            Ok(last)
        })();
        // The error's offset counts from the statement being prepared: the rest of `sql`.
        let at = match &result {
            Err(rusqlite::Error::SqlInputError { offset, sql: rest, .. }) => {
                usize::try_from(*offset).ok().map(|o| sql.len().saturating_sub(rest.len()) + o)
            }
            _ => None,
        };
        sink.finish(result.map_err(|e| e.to_string()), at);
    });
    Query { events, stop, interrupt }
}

/// Runs `sql`, several statements, as one transaction on the file at `path`.
pub(crate) async fn execute_atomically(path: String, sql: String) -> Result<(), String> {
    RT.spawn_blocking(move || -> rusqlite::Result<()> {
        let mut conn = sqlite_open(&path, false)?;
        let tx = conn.transaction()?;
        tx.execute_batch(&sql)?;
        tx.commit()
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

/// Fails unless the file at `path` exists and is a SQLite database. Awaitable from any executor.
pub(crate) async fn check_database(path: &str) -> Result<(), String> {
    let query = sqlite(path.to_string(), "select count(*) from sqlite_master".into());
    while let Ok(ev) = query.events.recv().await {
        if let Event::Error { message, .. } = ev {
            return Err(message);
        }
    }
    Ok(())
}

/// Prepares `sql` without running it, on a read-only connection; see [`crate::check`].
pub(crate) async fn check(path: String, sql: String) -> Result<(), CheckError> {
    let other = |message: String| CheckError { message, at: None, missing: false };
    RT.spawn_blocking(move || {
        let conn = sqlite_open(&path, true).map_err(|e| other(e.to_string()))?;
        match conn.prepare(&sql) {
            Ok(_) => Ok(()),
            Err(e) => {
                // Its message without the statement and offset it repeats.
                let (message, at) = match e {
                    rusqlite::Error::SqlInputError { offset, msg, .. } => (msg, usize::try_from(offset).ok()),
                    e => (e.to_string(), None),
                };
                // SQLite has no code for these; its messages are stable.
                let missing = message.starts_with("no such table") || message.starts_with("no such column");
                Err(CheckError { message, at, missing })
            }
        }
    })
    .await
    .map_err(|e| other(e.to_string()))?
}

/// What was read of the database, and its schema's version then.
struct Seen {
    version: rusqlite::Result<[i64; 2]>,
    /// `None` when that failed.
    origins: Option<Origins>,
}

/// Changes with any change to the tables or views, temporary ones included.
fn schema_version(conn: &rusqlite::Connection) -> rusqlite::Result<[i64; 2]> {
    let of = |db: &str| conn.query_row(&format!("pragma {db}.schema_version"), [], |r| r.get(0));
    Ok([of("main")?, of("temp")?])
}

/// What's known of the main database's columns, and the views that hold a union:
/// SQLite gives a union's columns the origins of its first query alone.
struct Origins {
    known: Known<Name>,
    unions: HashSet<String>,
}

impl Origins {
    fn load(conn: &rusqlite::Connection, rules: &Arc<[Rule]>) -> rusqlite::Result<Self> {
        let mut catalog = Catalog::new(rules, true);
        let list = |kind: &str| -> rusqlite::Result<Vec<(String, String)>> {
            let mut stmt = conn.prepare("select name, coalesce(sql, '') from main.sqlite_master where type = ?1")?;
            stmt.query_map([kind], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        };
        let mut columns = conn.prepare("select name from pragma_table_xinfo(?1, 'main')")?;
        for table in list("table")?.into_iter().map(|(name, _)| name).chain(["sqlite_master".into()]) {
            // A table whose extension isn't loaded can't be read; its columns stay unknown.
            let Ok(names) = columns.query_map([&table], |r| r.get::<_, String>(0)).and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>) else { continue };
            for column in names.iter().map(String::as_str).chain(["rowid"]) {
                catalog.column("main", &table, column, mask::name("main", &table, column));
            }
        }
        let views: Vec<_> = list("view")?.into_iter().map(|(name, sql)| (mask::words(&sql), name, sql)).collect();
        let mut unions = HashSet::new();
        // Views over one of those hold it too.
        while let Some((_, name, _)) = views.iter().find(|(words, name, _)| !unions.contains(&name.to_lowercase()) && holds_union(words, &unions)) {
            unions.insert(name.to_lowercase());
        }
        let mut origins = HashMap::new();
        for (words, view, sql) in &views {
            // One that no longer works can't be queried either.
            let Ok(stmt) = conn.prepare(&format!("select * from main.{}", crate::Dialect::SQLITE.ident(view))) else { continue };
            let trusted = !holds_union(words, &unions);
            catalog.view("main", view, Some(sql));
            for c in stmt.columns_with_metadata() {
                catalog.column("main", view, c.name(), mask::name("main", view, c.name()));
            }
            origins.insert(sql.clone(), stmt.columns_with_metadata().map(|c| origin(&c).filter(|_| trusted)).collect::<Vec<_>>());
        }
        while let Some((i, sql)) = catalog.next_view() {
            catalog.resolve(i, origins.get(&sql).cloned().ok_or(()));
        }
        Ok(Self { known: catalog.finish(), unions })
    }
}

fn holds_union(words: &HashSet<String>, unions: &HashSet<String>) -> bool {
    words.contains("union") || !words.is_disjoint(unions)
}

/// The table column `c` shows, seen through views and subqueries; `None` when it's computed.
fn origin(c: &rusqlite::ColumnMetadata<'_>) -> Option<Name> {
    Some(mask::name(c.database_name()?, c.table_name()?, c.origin_name()?))
}
