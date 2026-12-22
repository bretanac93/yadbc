//! The SQLite driver.

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;

use crate::Event;
use crate::check::CheckError;
use crate::query::{Interrupt, Query, RT, Sink};
use crate::transaction::{self, Tracker, TxState};

/// Opens an existing SQLite file; never creates one. Read-only also covers
/// databases it attaches.
pub(crate) fn sqlite_open(path: &str, read_only: bool) -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let mode = if read_only { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
    rusqlite::Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX)
}

/// A SQLite database file, and the connection its queries share, so a
/// transaction lasts from one to the next. Clones share it too, one query at a time.
#[derive(Clone)]
pub struct Sqlite {
    pub path: String,
    /// Opens it read-only.
    pub read_only: bool,
    /// Opened by the first query.
    conn: Arc<Mutex<Option<rusqlite::Connection>>>,
    /// Set once `conn` is open: stops its query without waiting for it.
    interrupt: Arc<OnceLock<rusqlite::InterruptHandle>>,
    pub(crate) tx: Tracker,
}

impl Sqlite {
    /// The file at `path`, writable.
    pub fn new(path: impl Into<String>) -> Self {
        Self::with_access(path.into(), false)
    }

    fn with_access(path: String, read_only: bool) -> Self {
        Self { path, read_only, conn: Arc::default(), interrupt: Arc::default(), tx: Tracker::default() }
    }

    /// Fails unless the file at `path` exists and is a SQLite database.
    pub(crate) async fn open(path: &str, read_only: bool) -> Result<Self, String> {
        check_database(path).await?;
        Ok(Self::with_access(path.into(), read_only))
    }

    /// Another connection to the same file.
    pub(crate) fn reconnect(&self) -> Self {
        Self::with_access(self.path.clone(), self.read_only)
    }

    pub(crate) fn query(&self, sql: String) -> Query {
        let (mut sink, events, stop) = Sink::new();
        let this = self.clone();
        thread::spawn(move || {
            let result = this.with_connection(|conn| {
                let result = run(conn, &sql, &mut sink, &this.tx);
                this.track(conn);
                result
            });
            // Closes the file if this was the last use of it, before saying it's done:
            // Windows won't delete an open one.
            drop(this);
            // The error's offset counts from the statement being prepared: the rest of `sql`.
            let at = match &result {
                Err(rusqlite::Error::SqlInputError { offset, sql: rest, .. }) => {
                    usize::try_from(*offset).ok().map(|o| sql.len().saturating_sub(rest.len()) + o)
                }
                _ => None,
            };
            sink.finish(result.map_err(|e| e.to_string()), at);
        });
        Query { events, stop, interrupt: Interrupt::Sqlite(self.interrupt.clone()) }
    }

    /// On a read-only connection of its own.
    pub(crate) fn query_read_only(&self, sql: String) -> Query {
        Self::with_access(self.path.clone(), true).query(sql)
    }

    /// Waits for the query before, opening the connection if this is the first.
    fn with_connection<T>(&self, work: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        // A panic in another query leaves the connection itself usable.
        let mut slot = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let conn = match &mut *slot {
            Some(conn) => conn,
            empty => {
                let conn = empty.insert(sqlite_open(&self.path, self.read_only)?);
                let _ = self.interrupt.set(conn.get_interrupt_handle());
                conn
            }
        };
        work(conn)
    }

    fn track(&self, conn: &rusqlite::Connection) {
        self.tx.set(state(conn));
    }

    /// Runs `sql`, several statements, all or none. Inside an open transaction
    /// they stay uncommitted with the rest of it.
    pub(crate) async fn execute_atomically(&self, sql: String) -> Result<(), String> {
        let this = self.clone();
        RT.spawn_blocking(move || {
            this.with_connection(|conn| {
                let joins = !conn.is_autocommit();
                conn.execute_batch(if joins { transaction::SAVEPOINT } else { "begin" })?;
                let end = if joins { transaction::RELEASE } else { "commit" };
                let result = conn.execute_batch(&sql).and_then(|()| conn.execute_batch(end));
                // Some errors, such as a full disk, have already undone everything.
                if result.is_err() && !conn.is_autocommit() {
                    let undo = if joins { format!("{}; {}", transaction::UNDO, transaction::RELEASE) } else { "rollback".into() };
                    let _ = conn.execute_batch(&undo);
                }
                this.track(conn);
                result
            })
            .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub(crate) async fn check(&self, sql: String) -> Result<(), CheckError> {
        check(self.path.clone(), sql).await
    }
}

fn state(conn: &rusqlite::Connection) -> TxState {
    if conn.is_autocommit() { TxState::AutoCommit } else { TxState::Open }
}

/// Runs `sql` against the SQLite file at `path`, which must already exist.
pub fn sqlite(path: String, sql: String) -> Query {
    Sqlite::new(path).query(sql)
}

/// Each statement in turn; like Postgres, each one with columns starts a new result.
fn run(conn: &rusqlite::Connection, sql: &str, sink: &mut Sink, tx: &Tracker) -> rusqlite::Result<u64> {
    use rusqlite::fallible_iterator::FallibleIterator as _;
    use rusqlite::types::ValueRef::*;
    let mut batch = rusqlite::Batch::new(conn, sql);
    let (mut last, mut any_columns) = (0u64, false);
    while let Some(mut stmt) = batch.next()? {
        if sink.stopped() {
            return Ok(last);
        }
        let n = stmt.column_count();
        if n > 0 {
            any_columns = true;
            if !sink.columns(stmt.column_names().map(String::from).collect()) {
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
        // A later statement may pause at the row cap with this one's transaction open.
        tx.set(state(conn));
    }
    Ok(last)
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
