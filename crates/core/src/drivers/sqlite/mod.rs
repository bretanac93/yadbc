//! The SQLite driver.

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::{Event, timeout};
use crate::check::CheckError;
use crate::mask::{self, Catalog, Known, Name, Rule, Statement};
use crate::query::{Interrupt, Owner, Query, RT, Sink, Stopper, Turn};
use crate::transaction::{CANCELED, Step, Tracker, Transaction, TxState};

/// Opens an existing SQLite file; never creates one. Read-only also covers
/// databases it attaches.
pub(crate) fn sqlite_open(path: &str, read_only: bool) -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let mode = if read_only { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
    rusqlite::Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX)
}

/// An open connection, and which file it has open.
struct Open {
    conn: rusqlite::Connection,
    file: Option<FileId>,
}

/// Device and inode.
type FileId = (u64, u64);

/// Which file is at `path`; None if there's none. A `file:` URI has none
/// either, so a file replaced behind one isn't noticed.
#[cfg(unix)]
fn file_id(path: &str) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// Windows doesn't let a file be replaced while SQLite has it open.
#[cfg(not(unix))]
fn file_id(_path: &str) -> Option<FileId> {
    None
}

const REPLACED: &str = "Database file replaced during the transaction. Roll back to open the new file.";

/// A SQLite database file, and the connection its queries share, so a
/// transaction lasts from one to the next. Clones share it too, one query at a time.
#[derive(Clone)]
pub struct Sqlite {
    pub path: String,
    /// Opens it read-only.
    pub read_only: bool,
    /// Opened by the first query.
    conn: Arc<Mutex<Option<Open>>>,
    /// See [`crate::Session::with_timeout`].
    pub(crate) limit: Option<Duration>,
    pub(crate) tx: Tracker,
    /// Interrupts `conn`, once that's open.
    interrupt: Arc<std::sync::Mutex<Option<rusqlite::InterruptHandle>>>,
    /// Set once nobody holds the session, see [`Owner`]; None in its own threads.
    gone: Arc<AtomicBool>,
    owner: Option<Arc<Owner>>,
    masks: Arc<[Rule]>,
}

impl Sqlite {
    /// The file at `path`, writable.
    pub fn new(path: impl Into<String>) -> Self {
        Self::with_access(path.into(), false, Arc::default())
    }

    fn with_access(path: String, read_only: bool, masks: Arc<[Rule]>) -> Self {
        let (gone, interrupt) = (Arc::<AtomicBool>::default(), Arc::<std::sync::Mutex<Option<rusqlite::InterruptHandle>>>::default());
        let handle = interrupt.clone();
        let owner = Owner::new(gone.clone(), move || {
            if let Some(handle) = &*handle.lock().unwrap_or_else(PoisonError::into_inner) {
                handle.interrupt();
            }
        });
        Self { path, read_only, conn: Arc::default(), limit: None, tx: Tracker::default(), interrupt, gone, owner: Some(owner), masks }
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

    /// Fails unless the file at `path` exists and is a SQLite database.
    pub(crate) async fn open(path: &str, read_only: bool) -> Result<Self, String> {
        check_database(path).await?;
        Ok(Self::with_access(path.into(), read_only, Arc::default()))
    }

    /// Another connection to the same file.
    pub(crate) fn reconnect(&self) -> Self {
        Self { limit: self.limit, ..Self::with_access(self.path.clone(), self.read_only, self.masks.clone()) }
    }

    pub(crate) fn query(&self, sql: String) -> Query {
        let sql = terminated(sql);
        let (mut sink, events, turn) = Sink::new();
        let (this, this_turn) = (Self { owner: None, ..self.clone() }, turn.clone());
        let handle = Arc::new(OnceLock::new());
        let interrupt = Arc::new(Interrupt::Sqlite(handle.clone()));
        let stop = interrupt.clone();
        thread::spawn(move || {
            let result = match RT.block_on(sink.wait(&this.conn, &this.gone)) {
                Some(mut slot) => {
                    let result = this.connection(&mut slot).and_then(|(conn, replaced)| {
                        let _ = handle.set(conn.get_interrupt_handle());
                        let _watch = timeout::watch(&this_turn, &stop, this.limit);
                        let result = lock_wait_within(conn, this.limit, || run(conn, &sql, &mut sink, &this, replaced));
                        this.track(conn);
                        result
                    });
                    RT.block_on(this_turn.end());
                    result
                }
                None => Ok(0),
            };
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
            let code = match &result {
                Err(rusqlite::Error::SqliteFailure(error, _) | rusqlite::Error::SqlInputError { error, .. }) => Some(error.extended_code.to_string()),
                _ => None,
            };
            sink.interrupted = result.as_ref().is_err_and(interrupted);
            sink.finish(result.map_err(message), at, code);
        });
        Query { events, stopper: Stopper { turn, interrupt }, _owner: self.owner.clone() }
    }

    /// On a read-only connection of its own.
    pub(crate) fn query_read_only(&self, sql: String) -> Query {
        Self { limit: self.limit, ..Self::with_access(self.path.clone(), true, self.masks.clone()) }.query(sql)
    }

    /// The connection, opened if this is its first use or another file has taken
    /// the path. True if one has, but a transaction is still open on the old one.
    fn connection<'a>(&self, slot: &'a mut Option<Open>) -> rusqlite::Result<(&'a rusqlite::Connection, bool)> {
        let replaced = slot.as_ref().is_some_and(|open| open.file.is_some() && open.file != file_id(&self.path));
        if replaced && slot.as_ref().is_some_and(|open| open.conn.is_autocommit()) {
            *slot = None;
        }
        let open = match slot {
            Some(open) => open,
            empty => {
                let conn = sqlite_open(&self.path, self.read_only)?;
                *self.interrupt.lock().unwrap_or_else(PoisonError::into_inner) = Some(conn.get_interrupt_handle());
                return Ok((&empty.insert(Open { conn, file: file_id(&self.path) }).conn, false));
            }
        };
        Ok((&open.conn, replaced))
    }

    fn track(&self, conn: &rusqlite::Connection) {
        self.tx.set(state(conn));
    }

    /// Runs `sql`, several statements, all or none. Inside an open transaction
    /// they stay uncommitted with the rest of it.
    pub(crate) async fn execute_atomically(&self, sql: String, before: Transaction) -> Result<(), String> {
        let sql = terminated(sql);
        let this = Self { owner: None, ..self.clone() };
        RT.spawn_blocking(move || {
            let turn = Arc::<Turn>::default();
            let mut slot = RT.block_on(turn.wait(&this.conn)).ok_or(CANCELED)?;
            before.check_same(&this.tx.get())?;
            let (conn, replaced) = this.connection(&mut slot).map_err(|e| e.to_string())?;
            if replaced {
                return Err(REPLACED.into());
            }
            let (joins, step) = (!conn.is_autocommit(), Step::new());
            let (begin, end) = if joins { (step.begin(), step.release()) } else { ("begin".into(), "commit".into()) };
            let handle = Arc::new(OnceLock::from(conn.get_interrupt_handle()));
            turn.start();
            let watch = timeout::watch(&turn, &Arc::new(Interrupt::Sqlite(handle)), this.limit);
            let result = lock_wait_within(conn, this.limit, || conn.execute_batch(&begin).and_then(|()| conn.execute_batch(&sql)));
            drop(watch);
            // Nothing after the work is stopped, the commit least of all.
            RT.block_on(turn.end());
            let result = result.and_then(|()| conn.execute_batch(&end));
            // Some errors, such as a full disk, have already undone everything.
            if result.is_err() && !conn.is_autocommit() {
                let undo = if joins { format!("{}; {}", step.undo(), step.release()) } else { "rollback".into() };
                let _ = conn.execute_batch(&undo);
            }
            this.track(conn);
            result.map_err(|e| {
                let interrupted = interrupted(&e);
                turn.failure(message(e), interrupted)
            })
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub(crate) async fn check(&self, sql: String) -> Result<(), CheckError> {
        check(self.path.clone(), sql).await
    }
}

/// `sql` with a NUL at its end. SQLite reads a script in place if it has one, and
/// otherwise copies all that's left of it for every statement.
fn terminated(mut sql: String) -> String {
    sql.push('\0');
    sql
}

/// What `e` says, without the NUL that [`terminated`] added to the SQL it quotes.
fn message(mut e: rusqlite::Error) -> String {
    if let rusqlite::Error::SqlInputError { sql, .. } = &mut e
        && sql.ends_with('\0')
    {
        sql.pop();
    }
    e.to_string()
}

/// Runs `work` waiting for another connection's lock only just longer than
/// `limit`: an interrupt doesn't end that wait, 5 s unless `pragma busy_timeout`
/// says otherwise.
fn lock_wait_within<T>(conn: &rusqlite::Connection, limit: Option<Duration>, work: impl FnOnce() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
    let Some(limit) = limit else { return work() };
    let wait = || conn.query_row("pragma busy_timeout", [], |row| row.get::<_, u32>(0)).map(|ms| Duration::from_millis(ms.into()));
    let (before, short) = (wait()?, limit.saturating_add(Duration::from_millis(100)));
    if before <= short {
        return work();
    }
    conn.busy_timeout(short)?;
    let result = work();
    // Unless `work` set another.
    if wait().is_ok_and(|now| now != short) {
        return result;
    }
    let _ = conn.busy_timeout(before);
    result
}

/// Whether an interrupt stopped it, or may have while it waited for a lock.
fn interrupted(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::OperationInterrupted | rusqlite::ErrorCode::DatabaseBusy))
}

fn state(conn: &rusqlite::Connection) -> TxState {
    if conn.is_autocommit() { TxState::AutoCommit } else { TxState::Open }
}

/// Whether `sql`, one statement, is a rollback. Anything not surely one isn't:
/// it decides what may still run on a file that was replaced.
fn is_rollback(sql: &str) -> bool {
    let mut rest = sql.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';');
    while let Some(after) = rest.strip_prefix("--").map(|c| c.split_once('\n')).or(rest.strip_prefix("/*").map(|c| c.split_once("*/"))) {
        rest = after.map_or("", |(_, after)| after.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';'));
    }
    rest.split(|c: char| !c.is_ascii_alphabetic()).next().is_some_and(|word| word.eq_ignore_ascii_case("rollback"))
}

/// Runs `sql` against the SQLite file at `path`, which must already exist.
pub fn sqlite(path: String, sql: String) -> Query {
    Sqlite::new(path).query(sql)
}

/// Each statement of `sql`, [`terminated`], in turn; like Postgres, each one with
/// columns starts a new result.
/// `replaced`: the file is no longer the one at its path, so only a rollback may run.
fn run(conn: &rusqlite::Connection, sql: &str, sink: &mut Sink, session: &Sqlite, replaced: bool) -> rusqlite::Result<u64> {
    use rusqlite::fallible_iterator::FallibleIterator as _;
    use rusqlite::types::ValueRef::*;
    let mut masking = session.has_masks().then(|| Masking::new(sql));
    let mut batch = rusqlite::Batch::new(conn, sql);
    let (mut last, mut any_columns) = (0u64, false);
    while let Some(mut stmt) = batch.next()? {
        if sink.skips_rest() {
            return Ok(last);
        }
        if replaced && !stmt.expanded_sql().is_some_and(|sql| is_rollback(&sql)) {
            return Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY), Some(REPLACED.into())));
        }
        let n = stmt.column_count();
        let changes_before = conn.total_changes();
        if n > 0 {
            any_columns = true;
            let masked = masking.as_mut().map_or_else(Vec::new, |m| m.masked(conn, &session.masks, &stmt));
            // As declared; an expression has none.
            let types = stmt.columns().map(|c| c.decl_type().map(String::from)).collect();
            if !sink.columns(stmt.column_names().map(String::from).collect(), masked, types) {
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
                    Blob(b) => sink.chunk.push_size(b.len()),
                }
            }
            count += 1;
            if !sink.row_done() {
                return Ok(count);
            }
        }
        if n > 0 || !any_columns {
            // `changes` keeps the last insert, update or delete's count through
            // statements that aren't one.
            last = match n {
                0 if conn.total_changes() == changes_before => 0,
                0 => conn.changes(),
                _ => count,
            };
        }
        // A later statement may pause at the row cap with this one's transaction open.
        session.track(conn);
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

/// What it takes to mask the results of one run.
struct Masking {
    read: Statement,
    origins: Option<Origins>,
    loaded: bool,
}

impl Masking {
    fn new(sql: &str) -> Self {
        Self { read: Statement::read(sql), origins: None, loaded: false }
    }

    /// Which of `stmt`'s columns to mask. Each run reads the tables again: another
    /// process, or an earlier run, may have changed them. So does each statement of
    /// a script that changes the schema. SQLite's `schema_version` can't tell when:
    /// a rollback takes it back.
    fn masked(&mut self, conn: &rusqlite::Connection, rules: &Arc<[Rule]>, stmt: &rusqlite::Statement<'_>) -> Vec<bool> {
        if !self.loaded || self.read.changes_schema() {
            self.origins = Origins::load(conn, rules).map_err(|e| eprintln!("Couldn't determine which columns to mask. All values are masked. {e}")).ok();
            self.loaded = true;
        }
        let origins = self.origins.as_ref();
        // What's in an attached file isn't known, nor what its views read.
        self.read.uncertain |= origins.is_some_and(|o| o.attached);
        let trusted = origins.is_some_and(|o| !holds_union(&self.read.words, &o.unions));
        let columns: Vec<_> = stmt.columns_with_metadata().map(|c| (c.name().to_string(), origin(&c).filter(|_| trusted))).collect();
        mask::masked(origins.map(|o| &o.known), &self.read, &columns)
    }
}

/// What's known of the main database's columns and the connection's temporary ones,
/// and the views that hold a union: SQLite gives a union's columns the origins of
/// its first query alone.
struct Origins {
    known: Known<Name>,
    unions: HashSet<String>,
    /// Whether another file is attached: it stays so from one run to the next.
    attached: bool,
}

impl Origins {
    fn load(conn: &rusqlite::Connection, rules: &Arc<[Rule]>) -> rusqlite::Result<Self> {
        let mut catalog = Catalog::new(rules, true);
        let list = |db: &str, kind: &str| -> rusqlite::Result<Vec<(String, String)>> {
            let mut stmt = conn.prepare(&format!("select name, coalesce(sql, '') from {db}.sqlite_master where type = ?1"))?;
            stmt.query_map([kind], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        };
        let mut columns = conn.prepare("select name from pragma_table_xinfo(?1, ?2)")?;
        let mut views = vec![];
        for (db, own) in [("main", "sqlite_master"), ("temp", "sqlite_temp_master")] {
            for table in list(db, "table")?.into_iter().map(|(name, _)| name).chain([own.into()]) {
                // A table whose extension isn't loaded can't be read; its columns stay unknown.
                let Ok(names) = columns.query_map([table.as_str(), db], |r| r.get::<_, String>(0)).and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>) else { continue };
                for column in names.iter().map(String::as_str).chain(["rowid"]) {
                    catalog.column(db, &table, column, mask::name(db, &table, column));
                }
            }
            views.extend(list(db, "view")?.into_iter().map(|(name, sql)| (db, mask::words(&sql), name, sql)));
        }
        let attached = conn.prepare("select 1 from pragma_database_list where name not in ('main', 'temp')")?.exists([])?;
        let mut unions = HashSet::new();
        // Views over one of those hold it too.
        while let Some((_, _, name, _)) = views.iter().find(|(_, words, name, _)| !unions.contains(&name.to_lowercase()) && holds_union(words, &unions)) {
            unions.insert(name.to_lowercase());
        }
        // In the order the catalog is given the views, which is how it numbers them.
        let mut origins = vec![];
        for (db, words, view, sql) in &views {
            // One that no longer works can't be queried either.
            let Ok(stmt) = conn.prepare(&format!("select * from {db}.{}", crate::Dialect::SQLITE.ident(view))) else { continue };
            let trusted = !holds_union(words, &unions);
            catalog.view(db, view, Some(sql));
            for c in stmt.columns_with_metadata() {
                catalog.column(db, view, c.name(), mask::name(db, view, c.name()));
            }
            origins.push(stmt.columns_with_metadata().map(|c| origin(&c).filter(|_| trusted)).collect::<Vec<_>>());
        }
        while let Some((i, _)) = catalog.next_view() {
            catalog.resolve(i, Ok(std::mem::take(&mut origins[i])));
        }
        Ok(Self { known: catalog.finish(), unions, attached })
    }
}

fn holds_union(words: &HashSet<String>, unions: &HashSet<String>) -> bool {
    words.contains("union") || !words.is_disjoint(unions)
}

/// The table column `c` shows, seen through views and subqueries; `None` when it's computed.
fn origin(c: &rusqlite::ColumnMetadata<'_>) -> Option<Name> {
    Some(mask::name(c.database_name()?, c.table_name()?, c.origin_name()?))
}
