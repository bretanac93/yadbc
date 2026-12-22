//! The MySQL driver (MariaDB speaks the same protocol).

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use mysql_async::prelude::Queryable as _;
use mysql_async::{ClientIdentity, Conn, Opts, OptsBuilder, SslOpts, Value};
use tokio::sync::Mutex;

use crate::check::CheckError;
use crate::connections::{ServerSettings, SslMode};
use crate::mask::{self, Catalog, Known, Masks, Name, Rule, Statement};
use crate::query::{Interrupt, Owner, Query, RT, Sink, Stopper, Turn};
use crate::tls::Trust;
use crate::transaction::{CANCELED, Step, Tracker, Transaction, TxState};
use crate::{auth, ssh};

/// An open MySQL connection. Cheap to clone; queries run one at a time.
#[derive(Clone)]
pub struct Mysql {
    conn: Arc<Mutex<Conn>>,
    /// The server's id for the connection, to cancel its query from another one.
    id: u32,
    /// Kept to open more connections like this one (password included, in memory only).
    opts: Opts,
    /// The SSH forwarding the connections go through, kept open while any use it.
    tunnel: Option<Arc<ssh::Tunnel>>,
    password_command: Option<String>,
    read_only: bool,
    /// Set when the connection is lost: queries need a new session.
    closed: Arc<AtomicBool>,
    pub(crate) tx: Tracker,
    /// Set once nobody holds the session, see [`Owner`]; None in its own threads.
    gone: Arc<AtomicBool>,
    owner: Option<Arc<Owner>>,
    masks: Masks<Name>,
    /// Set once this session may have a temporary table, with rules on: only it can
    /// see those, so what a computed column reads isn't certain any more.
    temporary: Arc<AtomicBool>,
}

/// What it takes to mask one query's results.
struct Masking {
    read: Statement,
    /// `None` when it may be out of date: everything is masked.
    known: Option<Arc<Known<Name>>>,
    /// The SQL may read something it doesn't name, so origins can't be trusted.
    indirect: bool,
    /// This session may have a temporary table.
    temporary: bool,
}

/// The server's message and code, as the `mysql` client shows them.
fn err(e: mysql_async::Error) -> String {
    match e {
        mysql_async::Error::Server(s) => format!("{} (error {})", s.message, s.code),
        e if e.to_string().contains("not valid for any names") => format!(
            "{e}\nThe certificate names no host, as MySQL's own generated ones don't. Under \
             Server certificate, turn off certificate checks, or give the server a certificate for its name."
        ),
        e if e.to_string().contains("invalid peer certificate") => format!(
            "{e}\nThe server's certificate isn't trusted. Under Server certificate, choose \
             its CA file, or turn off certificate checks."
        ),
        e => e.to_string(),
    }
}

/// Where in `sql` an error points: a syntax error's `near '…' at line N`, else
/// the first name it quotes ("Unknown column 'nope'").
fn position(message: &str, sql: &str) -> Option<usize> {
    if let Some(start) = message.find("near '") {
        let rest = &message[start + 6..];
        let end = rest.rfind("' at line ")?;
        let line: usize = rest[end + 10..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
        let from = sql.split_inclusive('\n').take(line - 1).map(str::len).sum::<usize>();
        let near = &rest[..end];
        // Nothing near: the statement ended too soon.
        return if near.is_empty() { Some(sql.trim_end().len()) } else { sql[from..].find(near).map(|i| from + i) };
    }
    let quoted = message.split('\'').nth(1)?;
    crate::check::find_name(quoted.rsplit('.').next()?, sql)
}

impl Mysql {
    /// Connects with saved settings: the password from the command, else
    /// `password`; through the SSH tunnel if there is one. With `read_only`
    /// the server refuses writes. Awaitable from any executor.
    pub async fn open(s: &ServerSettings, password: Option<String>, ssh_secret: Option<String>, read_only: bool) -> Result<Mysql, String> {
        let password = match &s.password_command {
            Some(command) => {
                let command = command.clone();
                Some(RT.spawn_blocking(move || auth::run_password_command(&command)).await.map_err(|e| e.to_string())??)
            }
            None => password,
        };
        let mut opts = OptsBuilder::default()
            .ip_or_hostname(s.host.clone())
            .tcp_port(s.port)
            .user(Some(s.user.clone()))
            .pass(password)
            .db_name((!s.database.is_empty()).then(|| s.database.clone()))
            .prefer_socket(false)
            // Statements are prepared only to check them, then closed.
            .stmt_cache_size(0);
        if read_only {
            opts = opts.init(vec!["set session transaction read only"]);
        }
        let tunnel = match &s.ssh {
            Some(t) => Some(Arc::new(ssh::open(t, ssh_secret, s.host.clone(), s.port).await?)),
            None => None,
        };
        if let Some(t) = &tunnel {
            opts = opts.ip_or_hostname("127.0.0.1").tcp_port(t.port);
        }
        let ssl = match s.ssl_mode {
            SslMode::Disable => None,
            _ => {
                let mut ssl = match &s.trust {
                    Trust::System => SslOpts::default(),
                    // The certificate must name the host too (the mysql client's
                    // VERIFY_IDENTITY). mysql_async's VERIFY_CA option misses rustls'
                    // hostname error, so there's no checking the CA alone.
                    Trust::CaFile(path) => SslOpts::default().with_root_certs(vec![std::path::PathBuf::from(path).into()]),
                    Trust::Insecure => SslOpts::default().with_danger_accept_invalid_certs(true),
                };
                if let Some(c) = &s.client_cert {
                    let path = |p: &str| std::path::PathBuf::from(p).into();
                    ssl = ssl.with_client_identity(Some(ClientIdentity::new(path(&c.cert), path(&c.key))));
                }
                if tunnel.is_some() {
                    ssl = ssl.with_danger_tls_hostname_override(Some(s.host.clone()));
                }
                Some(ssl)
            }
        };
        let plain = opts.clone();
        let result = Self::connect(Opts::from(opts.ssl_opts(ssl)), tunnel.clone()).await;
        let mut mysql = match result {
            // Prefer: a server without TLS gets a plain connection.
            Err(e) if s.ssl_mode == SslMode::Prefer && e.contains("TLS") && e.contains("not support") => Self::connect(Opts::from(plain), tunnel).await?,
            other => other?,
        };
        mysql.password_command = s.password_command.clone();
        mysql.read_only = read_only;
        Ok(mysql)
    }

    async fn connect(opts: Opts, tunnel: Option<Arc<ssh::Tunnel>>) -> Result<Mysql, String> {
        let task = RT.spawn(async move {
            let conn = Conn::new(opts.clone()).await.map_err(err)?;
            let tx = Tracker::default();
            // The server may start connections with auto-commit off.
            track(&tx, &conn);
            let (id, conn, gone) = (conn.id(), Arc::new(Mutex::new(conn)), Arc::<AtomicBool>::default());
            let owner = Owner::new(gone.clone(), {
                let (opts, conn, tunnel) = (opts.clone(), conn.clone(), tunnel.clone());
                // Idle, it closes by itself.
                move || {
                    if conn.try_lock().is_err() {
                        tell(opts, format!("kill {id}"), tunnel);
                    }
                }
            });
            Ok(Mysql {
                id,
                conn,
                gone,
                owner: Some(owner),
                opts,
                tunnel,
                password_command: None,
                read_only: false,
                closed: Arc::new(AtomicBool::new(false)),
                tx,
                masks: Masks::default(),
                temporary: Arc::default(),
            })
        });
        task.await.map_err(|e| e.to_string())?
    }

    /// Connects with a `mysql://user:password@host:port/database` URL, without TLS.
    pub async fn connect_url(url: &str) -> Result<Mysql, String> {
        Self::connect(Opts::from_url(url).map_err(|e| e.to_string())?, None).await
    }

    /// Marks the columns `rules` cover as masked in every result, here and on
    /// connections opened from this one.
    pub(crate) async fn with_masks(mut self, rules: &[Rule]) -> Self {
        self.masks = Masks::new(rules);
        self.load_masks().await
    }

    /// Reads the tables to mask over this connection, before anything else runs on it.
    async fn load_masks(self) -> Self {
        if self.has_masks() {
            let changes = self.masks.changes();
            let known = load(&mut *self.conn.lock().await, &self.masks.rules).await;
            self.masks.set(changes, known.map_err(err));
        }
        self
    }

    /// Reads the tables again if the schema changed, from another connection: a
    /// query of ours on this one would reset what `row_count()` and `show warnings` say.
    async fn catch_up(&self) {
        if !self.masks.is_stale() {
            return;
        }
        let changes = self.masks.changes();
        let refresh = async {
            let aside = self.connect_again().await?;
            let known = load(&mut *aside.conn.lock().await, &self.masks.rules).await;
            self.masks.set(changes, known.map_err(err));
            Ok::<_, String>(())
        };
        match tokio::time::timeout(REFRESH_WITHIN, refresh).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("couldn't read the tables to mask: {e}"),
            Err(_) => eprintln!("couldn't read the tables to mask in time"),
        }
    }

    pub(crate) fn has_masks(&self) -> bool {
        !self.masks.is_empty()
    }

    /// Another connection to the same server, as the same user.
    pub async fn reconnect(&self) -> Result<Mysql, String> {
        let mut mysql = self.connect_again().await?;
        mysql.masks = self.masks.fork();
        Ok(mysql.load_masks().await)
    }

    async fn connect_again(&self) -> Result<Mysql, String> {
        let mut opts = OptsBuilder::from_opts(self.opts.clone());
        if let Some(command) = &self.password_command {
            let command = command.clone();
            let password = RT.spawn_blocking(move || auth::run_password_command(&command)).await.map_err(|e| e.to_string())??;
            opts = opts.pass(Some(password));
        }
        let mut mysql = Self::connect(Opts::from(opts), self.tunnel.clone()).await?;
        mysql.password_command = self.password_command.clone();
        mysql.read_only = self.read_only;
        Ok(mysql)
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    fn note(&self, e: mysql_async::Error) -> String {
        if e.is_fatal() {
            self.closed.store(true, Ordering::Relaxed);
        }
        err(e)
    }

    /// Like [`track`] after an error or a cancel, which come without the
    /// state: a deadlock ends the transaction, most errors don't.
    async fn ask_state(&self, conn: &mut Conn) {
        // The first reads what the stopped query left, and may get its error.
        if conn.ping().await.is_ok() || conn.ping().await.is_ok() {
            track(&self.tx, conn);
        }
    }

    /// Runs `sql`, several statements, all or none. Inside an open transaction
    /// they stay uncommitted with the rest of it. Statements such as `create
    /// table` commit on their own in MySQL, so only data changes undo.
    pub(crate) async fn execute_atomically(&self, sql: String, before: Transaction) -> Result<(), String> {
        self.within(|conn| conn.query_drop(sql), before, true, Arc::default()).await
    }

    /// Runs `work` in a transaction, or in part of the one open now, and keeps
    /// what it did if it succeeds and `keep` says so. A task of its own: it
    /// finishes, undo included, even if the caller stops waiting. A cancel
    /// through `turn` only ever reaches `work` itself.
    async fn within<T: Send + 'static>(
        &self,
        work: impl for<'a> FnOnce(&'a mut Conn) -> futures_util::future::BoxFuture<'a, mysql_async::Result<T>> + Send + 'static,
        before: Transaction,
        keep: bool,
        turn: Arc<Turn>,
    ) -> Result<T, String> {
        let this = Mysql { owner: None, ..self.clone() };
        RT.spawn(async move {
            let Some(mut conn) = turn.wait(&this.conn).await else { return Err(CANCELED.into()) };
            // `start transaction` would commit the one that's open.
            let now = this.tx.get();
            before.check_same(&now)?;
            let (joins, step) = (now.holds_writes(), Step::new());
            conn.query_drop(if joins { step.begin() } else { "start transaction".into() }).await.map_err(|e| this.note(e))?;
            let result = if turn.start() && !this.gone.load(Ordering::SeqCst) { Some(work(&mut conn).await) } else { None };
            turn.end().await;
            let keep = keep && matches!(result, Some(Ok(_)));
            let mut ended = Ok(());
            if joins && !keep {
                ended = conn.query_drop(step.undo()).await;
            }
            if ended.is_ok() {
                let end = if joins { step.release() } else if keep { "commit".into() } else { "rollback".into() };
                ended = conn.query_drop(end).await;
            }
            this.ask_state(&mut conn).await;
            let value = match result {
                Some(result) if !turn.stopped() => result.map_err(|e| this.note(e))?,
                _ => return Err(CANCELED.into()),
            };
            match ended {
                // Nothing to undo or release: a statement such as `create table`
                // committed, which ends the savepoint too.
                Err(mysql_async::Error::Server(e)) if joins && e.code == 1305 => Ok(value),
                ended => ended.map(|()| value).map_err(|e| this.note(e)),
            }
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Prepares `sql` without running it: the server parses it and checks names.
    pub(crate) async fn check(&self, sql: String) -> Result<(), CheckError> {
        let this = self.clone();
        let other = |message: String| CheckError { message, at: None, missing: false };
        RT.spawn(async move {
            let mut conn = this.conn.lock().await;
            match conn.prep(&sql).await {
                Ok(stmt) => conn.close(stmt).await.map_err(|e| other(this.note(e))),
                Err(e) => {
                    // No such table, column or database.
                    let missing = matches!(&e, mysql_async::Error::Server(s) if [1146, 1054, 1049].contains(&s.code));
                    let message = this.note(e);
                    Err(CheckError { at: position(&message, &sql), message, missing })
                }
            }
        })
        .await
        .map_err(|e| other(e.to_string()))?
    }

    /// The first column of each row of `sql`'s last result, inside a transaction
    /// that is always rolled back: for EXPLAIN ANALYZE, which runs the statement.
    pub(crate) async fn rolled_back(&self, sql: String, stopper: &Stopper) -> Result<Vec<String>, String> {
        let rows = self.within(|conn| conn.query::<Option<String>, _>(sql), self.tx.get(), false, stopper.turn.clone()).await?;
        Ok(rows.into_iter().flatten().collect())
    }

    /// Streams `sql`'s results as text.
    pub fn query(&self, sql: String) -> Query {
        self.run(sql, false)
    }

    /// Like [`Mysql::query`], for one statement that can't change anything: it runs
    /// in a read-only transaction that is always rolled back. More than one
    /// statement is refused, so none of them can end that transaction early.
    pub fn query_read_only(&self, sql: String) -> Query {
        self.run(sql, true)
    }

    fn run(&self, sql: String, read_only: bool) -> Query {
        let (mut sink, events, turn) = Sink::new();
        let (this, this_turn) = (Mysql { owner: None, ..self.clone() }, turn.clone());
        let text = sql.clone();
        // The stream is driven by RT; this thread only blocks on the bounded
        // channel when the UI falls behind, which a runtime worker must not do.
        thread::spawn(move || {
            let result = RT.block_on(async {
                let Some(mut conn) = sink.wait(&this.conn, &this.gone).await else { return Ok(0) };
                let masking = if this.has_masks() {
                    let read = Statement::read(&text);
                    this.catch_up().await;
                    // A procedure may make one too.
                    if ["temporary", "call", "execute"].iter().any(|w| read.words.contains(*w)) {
                        this.temporary.store(true, Ordering::Relaxed);
                    }
                    let temporary = this.temporary.load(Ordering::Relaxed);
                    let indirect = read.uncertain;
                    let read = Statement { uncertain: indirect || temporary, ..read };
                    Some(Masking { read, known: this.masks.known(), indirect, temporary })
                } else {
                    None
                };
                // With one open, auto-commit may be off: after a commit in the
                // script, any statement could begin the next.
                this.tx.set_unsettled(this.tx.get().state != TxState::AutoCommit || may_open_transaction(&sql));
                let mut began = false;
                let result = async {
                    if read_only {
                        // Preparing refuses more than one statement.
                        let stmt = conn.prep(&sql).await?;
                        conn.close(stmt).await?;
                        conn.query_drop("start transaction read only").await?;
                        began = true;
                    }
                    // Stopped, or the tab closed, during the work above.
                    if sink.unwanted() || this.gone.load(Ordering::SeqCst) {
                        return Ok(0);
                    }
                    drop(conn.query_iter(sql).await?);
                    track(&this.tx, &conn);
                    let mut result = mysql_async::QueryResult::<mysql_async::TextProtocol>::new(&mut *conn);
                    // A statement without rows has already reported its count.
                    let (mut rows, mut affected, mut has_columns) = (0u64, result.affected_rows(), false);
                    while !result.is_empty() {
                        let columns = result.columns().unwrap_or_default();
                        let kinds: Vec<Cell> = columns.iter().map(cell).collect();
                        if !columns.is_empty() {
                            has_columns = true;
                            let masked = masking.as_ref().map_or_else(Vec::new, |Masking { read, known, indirect, temporary }| {
                                let origins = if *indirect { vec![None; columns.len()] } else { shown(&text, &columns) };
                                // Made elsewhere since: known for the next query. A temporary
                                // table never is, so don't look for it each time.
                                if !temporary && known.as_ref().is_some_and(|k| origins.iter().flatten().any(|o| !k.has(o))) {
                                    this.masks.changed();
                                }
                                let columns: Vec<_> = columns.iter().map(|c| c.name_str().into_owned()).zip(origins).collect();
                                mask::masked(known.as_deref(), read, &columns)
                            });
                            if !sink.columns(columns.iter().map(|c| c.name_str().into_owned()).collect(), masked) {
                                return Ok(rows);
                            }
                        }
                        while let Some(row) = result.next().await? {
                            for (i, &kind) in kinds.iter().enumerate() {
                                match (row.as_ref(i), kind) {
                                    (None | Some(Value::NULL), _) => sink.chunk.push(None),
                                    (Some(Value::Bytes(b)), Cell::Binary) => sink.chunk.push_fmt(format_args!("<blob {} bytes>", b.len())),
                                    (Some(Value::Bytes(b)), Cell::Bits) => {
                                        sink.chunk.push_fmt(b.iter().fold(0u64, |n, &byte| n << 8 | u64::from(byte)))
                                    }
                                    (Some(Value::Bytes(b)), Cell::Text) => sink.chunk.push(Some(&String::from_utf8_lossy(b))),
                                    (Some(v), _) => sink.chunk.push(Some(&v.as_sql(true))),
                                }
                            }
                            rows += 1;
                            if !sink.row_done() {
                                return Ok(rows);
                            }
                        }
                        affected = result.affected_rows();
                        // Between results, note what the last statement did. The
                        // driver only shows the state while no result borrows it.
                        drop(result);
                        track(&this.tx, &conn);
                        result = mysql_async::QueryResult::new(&mut *conn);
                    }
                    // A later statement's error is held back for the next query
                    // unless it's asked for.
                    result.drop_result().await?;
                    Ok::<_, mysql_async::Error>(if has_columns { rows } else { affected })
                }
                .await;
                if began {
                    let _ = conn.query_drop("rollback").await;
                }
                if result.is_err() || sink.unwanted() {
                    this.ask_state(&mut conn).await;
                } else {
                    track(&this.tx, &conn);
                }
                this.tx.set_unsettled(false);
                if masking.is_some_and(|m| m.read.changes_schema()) {
                    this.masks.changed();
                }
                this_turn.end().await;
                result
            });
            let result = result.map_err(|e| this.note(e));
            let at = result.as_ref().err().and_then(|m| position(m, &text));
            sink.finish(result, at);
        });
        Query { events, stopper: Stopper { turn, interrupt: self.interrupt() }, _owner: self.owner.clone() }
    }

    pub(crate) fn interrupt(&self) -> Interrupt {
        Interrupt::Mysql(self.opts.clone(), self.id)
    }
}

/// Whether running `sql` may open a transaction before the server says so.
/// Only for asking before a close, so it errs towards yes.
fn may_open_transaction(sql: &str) -> bool {
    // `call` and `execute` run statements that aren't in the text.
    const WORDS: [&str; 7] = ["begin", "start", "autocommit", "chain", "completion_type", "call", "execute"];
    sql.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|word| WORDS.iter().any(|w| w.eq_ignore_ascii_case(word)))
}

/// Notes the transaction state the server gave with its last answer.
fn track(tx: &Tracker, conn: &Conn) {
    use mysql_async::consts::StatusFlags;
    let Some(ok) = conn.last_ok_packet() else { return };
    let flags = ok.status_flags();
    tx.set(if flags.contains(StatusFlags::SERVER_STATUS_IN_TRANS) {
        TxState::Open
    } else if flags.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT) {
        TxState::AutoCommit
    } else {
        TxState::Manual
    });
}

#[derive(Clone, Copy)]
enum Cell {
    Text,
    /// Binary strings and blobs: shown by size, like SQLite's.
    Binary,
    /// `bit(n)`: sent as bytes, shown as a number.
    Bits,
}

fn cell(c: &mysql_async::Column) -> Cell {
    use mysql_async::consts::ColumnType::*;
    // 63 is the `binary` character set; numbers and dates have it too.
    match c.column_type() {
        MYSQL_TYPE_BIT => Cell::Bits,
        MYSQL_TYPE_STRING | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR | MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
            if c.character_set() == 63 =>
        {
            Cell::Binary
        }
        _ => Cell::Text,
    }
}

/// Stops connection `id`'s query from a new connection, as MySQL wants.
pub(crate) fn cancel(opts: Opts, id: u32) -> tokio::task::JoinHandle<()> {
    tell(opts, format!("kill query {id}"), None)
}

/// Runs `sql` on a connection of its own, keeping `tunnel` open until it has.
fn tell(opts: Opts, sql: String, tunnel: Option<Arc<ssh::Tunnel>>) -> tokio::task::JoinHandle<()> {
    RT.spawn(async move {
        let _tunnel = tunnel;
        if let Ok(mut conn) = Conn::new(opts).await {
            let _ = conn.query_drop(sql).await;
            let _ = conn.disconnect().await;
        }
    })
}

/// Longest a query waits for the tables to be read again.
const REFRESH_WITHIN: Duration = Duration::from_secs(10);

/// The table columns `sql`'s result columns show; `None` for computed ones, and
/// for all when it has a nested query: a column's original name is then the one
/// that query gave it.
fn shown(sql: &str, columns: &[mysql_async::Column]) -> Vec<Option<Name>> {
    let nested = mask::count_word(sql, "select") + mask::count_word(sql, "table") > 1;
    let origin = |c: &mysql_async::Column| {
        let (schema, table, column) = (c.schema_str(), c.org_table_str(), c.org_name_str());
        (!nested && ![&schema, &table, &column].iter().any(|s| s.is_empty())).then(|| mask::name(&schema, &table, &column))
    };
    columns.iter().map(origin).collect()
}

/// Whether a system column shows other columns' values: the samples kept for the
/// planner, or the SQL sessions ran, which for a save holds real keys.
fn copies(schema: &str, table: &str, column: &str) -> bool {
    const SQL: [&str; 9] = [
        "sql_text", "query_sample_text", "info", "processlist_info", "argument",
        "current_statement", "last_statement", "waiting_query", "blocking_query",
    ];
    let column = column.to_lowercase();
    match schema.to_lowercase().as_str() {
        "information_schema" => [("column_statistics", "histogram"), ("processlist", "info")].contains(&(table.to_lowercase().as_str(), column.as_str())),
        "performance_schema" | "sys" | "mysql" => SQL.contains(&column.as_str()),
        _ => false,
    }
}

/// Reads every table and view column, and what the views that matter read.
async fn load(conn: &mut Conn, rules: &Arc<[Rule]>) -> mysql_async::Result<Known<Name>> {
    let mut catalog = Catalog::new(rules, false).with_copies(copies);
    let views: Vec<(String, String, Option<String>)> = conn
        .query(
            "select table_schema, table_name, view_definition from information_schema.views \
             where table_schema not in ('sys', 'mysql', 'performance_schema', 'information_schema')",
        )
        .await?;
    for (schema, name, sql) in &views {
        // Empty without the right to see it.
        catalog.view(schema, name, sql.as_deref().filter(|s| !s.is_empty()));
    }
    let columns: Vec<(String, String, String)> =
        conn.query("select table_schema, table_name, column_name from information_schema.columns order by table_schema, table_name, ordinal_position").await?;
    for (schema, table, column) in &columns {
        catalog.column(schema, table, column, mask::name(schema, table, column));
    }
    while let Some((i, sql)) = catalog.next_view() {
        let origins = match conn.prep(&sql).await {
            Ok(stmt) => {
                let origins = shown(&sql, &stmt.columns());
                conn.close(stmt).await?;
                Ok(origins)
            }
            Err(_) => Err(()),
        };
        catalog.resolve(i, origins);
    }
    Ok(catalog.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Event;

    #[test]
    fn a_statement_canceled_while_tables_are_read_never_runs() {
        let Some(my) = crate::tests::mysql() else { return };
        let my = RT.block_on(my.with_masks(&mask::parse("email").unwrap()));
        RT.block_on(my.execute_atomically("drop table if exists yadbc_stop; create table yadbc_stop (x int)".into(), Transaction::default())).unwrap();
        // The query connects again to read them: slowly, so there's time to stop it.
        let my = Mysql { password_command: Some(format!("sleep 0.3; echo {}", my.opts.pass().unwrap_or_default())), ..my };
        my.masks.changed();
        let query = my.query("insert into yadbc_stop values (1)".into());
        thread::sleep(Duration::from_millis(100));
        query.cancel();
        assert!(matches!(query.events.recv_blocking(), Ok(Event::Canceled)));
        let rs = RT.block_on(crate::schema::collect(my.query("select count(*) from yadbc_stop".into()))).unwrap();
        assert_eq!(rs.get(0, 0), Some("0"));
        RT.block_on(my.execute_atomically("drop table yadbc_stop".into(), Transaction::default())).unwrap();
    }
}
