//! The MySQL driver (MariaDB speaks the same protocol).

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use mysql_async::prelude::Queryable as _;
use mysql_async::{ClientIdentity, Conn, Opts, OptsBuilder, SslOpts, Value};
use tokio::sync::Mutex;

use crate::check::CheckError;
use crate::connections::{ServerSettings, SslMode};
use crate::query::{Interrupt, Owner, Query, RT, Sink, Stopper, Turn};
use crate::tls::Trust;
use crate::transaction::{CANCELED, Step, Tracker, Transaction, TxState};
use crate::{auth, ssh, timeout};

/// An open MySQL connection. Cheap to clone; queries run one at a time.
#[derive(Clone)]
pub struct Mysql {
    /// None once it was given up on, which closed it.
    conn: Arc<Mutex<Option<Conn>>>,
    /// The server's id for the connection, to cancel its query from another one.
    id: u32,
    /// When it connected. Not an `Instant`, which can stop while the computer sleeps.
    since: SystemTime,
    /// Kept to open more connections like this one (password included, in memory only).
    opts: Opts,
    /// The SSH forwarding the connections go through, kept open while any use it.
    tunnel: Option<Arc<ssh::Tunnel>>,
    password_command: Option<String>,
    read_only: bool,
    /// Set when the connection is lost: queries need a new session.
    closed: Arc<AtomicBool>,
    /// See [`crate::Session::with_timeout`].
    pub(crate) limit: Option<Duration>,
    pub(crate) tx: Tracker,
    /// Set once nobody holds the session, see [`Owner`]; None in its own threads.
    gone: Arc<AtomicBool>,
    owner: Option<Arc<Owner>>,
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

/// Whether `kill query` stopped it, in general or in the middle of a sort.
fn interrupted(e: &mysql_async::Error) -> bool {
    matches!(e, mysql_async::Error::Server(s) if [1317, 1028].contains(&s.code))
}

/// What a run gets once the connection was given up on.
fn gone() -> mysql_async::Error {
    mysql_async::Error::Io(std::io::Error::new(std::io::ErrorKind::NotConnected, "The connection was lost.").into())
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
            let (id, conn, gone) = (conn.id(), Arc::new(Mutex::new(Some(conn))), Arc::<AtomicBool>::default());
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
                since: SystemTime::now(),
                conn,
                gone,
                owner: Some(owner),
                opts,
                tunnel,
                password_command: None,
                read_only: false,
                closed: Arc::new(AtomicBool::new(false)),
                limit: None,
                tx,
            })
        });
        task.await.map_err(|e| e.to_string())?
    }

    /// Connects with a `mysql://user:password@host:port/database` URL, without TLS.
    pub async fn connect_url(url: &str) -> Result<Mysql, String> {
        Self::connect(Opts::from_url(url).map_err(|e| e.to_string())?, None).await
    }

    /// Another connection to the same server, as the same user.
    pub async fn reconnect(&self) -> Result<Mysql, String> {
        let mut opts = OptsBuilder::from_opts(self.opts.clone());
        if let Some(command) = &self.password_command {
            let command = command.clone();
            let password = RT.spawn_blocking(move || auth::run_password_command(&command)).await.map_err(|e| e.to_string())??;
            opts = opts.pass(Some(password));
        }
        let mut mysql = Self::connect(Opts::from(opts), self.tunnel.clone()).await?;
        mysql.password_command = self.password_command.clone();
        mysql.read_only = self.read_only;
        mysql.limit = self.limit;
        Ok(mysql)
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Closes a connection that stopped answering, before anything else gets a
    /// turn on it. The server could go on with the statement, and keep its locks,
    /// long after, so it's told too.
    fn close(&self, conn: &mut Option<Conn>) {
        self.closed.store(true, Ordering::Relaxed);
        // Its socket goes with it.
        *conn = None;
        kill(self.opts.clone(), self.id, self.since, self.tunnel.clone());
    }

    pub(crate) fn interrupt(&self) -> Arc<Interrupt> {
        Arc::new(Interrupt::Mysql(self.opts.clone(), self.id))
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
            let Some(mut slot) = turn.wait(&this.conn).await else { return Err(CANCELED.into()) };
            let Some(conn) = slot.as_mut() else { return Err(err(gone())) };
            // `start transaction` would commit the one that's open.
            let now = this.tx.get();
            before.check_same(&now)?;
            let (joins, step) = (now.holds_writes(), Step::new());
            let watch = timeout::watch(&turn, &this.interrupt(), this.limit);
            let mut began = false;
            let result = turn
                .clock
                .unless_given_up(async {
                    conn.query_drop(if joins { step.begin() } else { "start transaction".into() }).await?;
                    began = true;
                    if !turn.start() || this.gone.load(Ordering::SeqCst) {
                        return Ok(None);
                    }
                    work(conn).await.map(Some)
                })
                .await;
            drop(watch);
            // Nothing after the work is stopped, the commit least of all.
            turn.end().await;
            let result = result.unwrap_or_else(|| {
                this.close(&mut slot);
                Err(gone())
            });
            let failure = |e| {
                let stopped = interrupted(&e);
                turn.failure(this.note(e), stopped)
            };
            let Some(conn) = slot.as_mut().filter(|_| began && !result.as_ref().is_err_and(mysql_async::Error::is_fatal)) else {
                // Nothing to undo, or nothing to undo it on.
                return Err(result.err().map_or_else(|| CANCELED.into(), failure));
            };
            // A stopped `explain analyze` succeeds, with part of the plan. Only
            // work that's kept can be trusted to have finished.
            let cut_short = turn.clock.late(true).filter(|_| !keep);
            let keep = keep && matches!(result, Ok(Some(_)));
            let finish = async {
                let mut ended = Ok(());
                if joins && !keep {
                    ended = conn.query_drop(step.undo()).await;
                }
                if ended.is_ok() {
                    let end = if joins { step.release() } else if keep { "commit".into() } else { "rollback".into() };
                    ended = conn.query_drop(end).await;
                }
                this.ask_state(conn).await;
                ended
            };
            // A commit has no limit.
            let ended = if keep && !joins { Some(finish.await) } else { turn.clock.clean_up(this.limit, finish).await };
            let Some(ended) = ended else {
                this.close(&mut slot);
                return Err(failure(gone()));
            };
            let value = match result {
                Ok(Some(_)) if !turn.stopped() && let Some(late) = cut_short => return Err(late.to_string()),
                Ok(Some(value)) if !turn.stopped() => value,
                Ok(_) => return Err(CANCELED.into()),
                Err(e) => return Err(failure(e)),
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
            let mut slot = this.conn.lock().await;
            let Some(conn) = slot.as_mut() else { return Err(other(err(gone()))) };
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
        let interrupt = self.interrupt();
        let stop = interrupt.clone();
        let text = sql.clone();
        // The stream is driven by RT; this thread only blocks on the bounded
        // channel when the UI falls behind, which a runtime worker must not do.
        thread::spawn(move || {
            let result = RT.block_on(async {
                let Some(mut slot) = sink.wait(&this.conn, &this.gone).await else { return Ok(0) };
                let Some(conn) = slot.as_mut() else { return Err(gone()) };
                let watch = timeout::watch(&this_turn, &stop, this.limit);
                // With one open, auto-commit may be off: after a commit in the
                // script, any statement could begin the next.
                this.tx.set_unsettled(this.tx.get().state != TxState::AutoCommit || may_open_transaction(&sql));
                let mut began = false;
                let work = async {
                    if read_only {
                        // Preparing refuses more than one statement.
                        let stmt = conn.prep(&sql).await?;
                        conn.close(stmt).await?;
                        conn.query_drop("start transaction read only").await?;
                        began = true;
                    }
                    if sink.stopped() {
                        return Ok(0);
                    }
                    drop(conn.query_iter(sql).await?);
                    track(&this.tx, conn);
                    let mut result = mysql_async::QueryResult::<mysql_async::TextProtocol>::new(&mut *conn);
                    // A statement without rows has already reported its count.
                    let (mut rows, mut affected, mut has_columns) = (0u64, result.affected_rows(), false);
                    while !result.is_empty() {
                        let columns = result.columns().unwrap_or_default();
                        let kinds: Vec<Cell> = columns.iter().map(cell).collect();
                        if !columns.is_empty() {
                            has_columns = true;
                            if !sink.columns(columns.iter().map(|c| c.name_str().into_owned()).collect()) {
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
                        track(&this.tx, conn);
                        result = mysql_async::QueryResult::new(&mut *conn);
                    }
                    // A later statement's error is held back for the next query
                    // unless it's asked for.
                    result.drop_result().await?;
                    Ok::<_, mysql_async::Error>(if has_columns { rows } else { affected })
                };
                let result = this_turn.clock.unless_given_up(work).await;
                drop(watch);
                let Some(result) = result else {
                    this.close(&mut slot);
                    this.tx.set_unsettled(false);
                    this_turn.end().await;
                    return Err(gone());
                };
                let answers = !result.as_ref().is_err_and(mysql_async::Error::is_fatal);
                let clean_up = async {
                    if began && answers {
                        let _ = conn.query_drop("rollback").await;
                    }
                    if !answers {
                        // Asking it for the state could take forever.
                    } else if result.is_err() || sink.unwanted() {
                        this.ask_state(conn).await;
                    } else {
                        track(&this.tx, conn);
                    }
                };
                let answered = this_turn.clock.clean_up(this.limit, clean_up).await.is_some();
                if !answered {
                    this.close(&mut slot);
                }
                this.tx.set_unsettled(false);
                this_turn.end().await;
                if answered { result } else { Err(gone()) }
            });
            let code = match &result {
                Err(mysql_async::Error::Server(s)) => Some(s.code.to_string()),
                _ => None,
            };
            sink.interrupted = result.as_ref().is_err_and(interrupted);
            let result = result.map_err(|e| this.note(e));
            let at = result.as_ref().err().and_then(|m| position(m, &text));
            sink.finish(result, at, code);
        });
        Query { events, stopper: Stopper { turn, interrupt }, _owner: self.owner.clone() }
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

/// Ends connection `id` on the server, which rolls back and frees its locks. The
/// server can't be reached now, so this goes on trying for a few minutes. If it
/// restarted since the connection was opened, the id may be someone else's.
fn kill(opts: Opts, id: u32, since: SystemTime, tunnel: Option<Arc<ssh::Tunnel>>) {
    const TRY_FOR: Duration = Duration::from_secs(5);
    RT.spawn(async move {
        let _tunnel = tunnel;
        for _ in 0..24 {
            let killed = tokio::time::timeout(TRY_FOR, async {
                let mut conn = Conn::new(opts.clone()).await?;
                let uptime: Option<(String, u64)> = conn.query_first("show global status like 'Uptime'").await?;
                if same_server(uptime.map(|(_, seconds)| seconds), since) {
                    conn.query_drop(format!("kill {id}")).await?;
                }
                conn.disconnect().await
            });
            match killed.await {
                Ok(Ok(())) => return,
                // No such connection.
                Ok(Err(mysql_async::Error::Server(e))) if e.code == 1094 => return,
                _ => {}
            }
            tokio::time::sleep(TRY_FOR).await;
        }
    });
}

/// Whether a server up for `uptime` seconds has been since `since`, for certain.
fn same_server(uptime: Option<u64>, since: SystemTime) -> bool {
    uptime.zip(since.elapsed().ok()).is_some_and(|(up, age)| up > age.as_secs())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restarted_server_isnt_told_to_kill() {
        let ago = |s| SystemTime::now() - Duration::from_secs(s);
        assert!(same_server(Some(100), ago(50)));
        assert!(!same_server(Some(20), ago(50)), "restarted since");
        assert!(!same_server(None, ago(50)), "it didn't say");
        assert!(!same_server(Some(100), SystemTime::now() + Duration::from_secs(50)), "the computer's clock was changed");

        let Some(my) = crate::tests::mysql() else { return };
        RT.block_on(async {
            let mut victim = Conn::new(my.opts.clone()).await.unwrap();
            let wait = || tokio::time::sleep(Duration::from_secs(1));
            kill(my.opts.clone(), victim.id(), SystemTime::UNIX_EPOCH, None);
            wait().await;
            victim.ping().await.expect("it's someone else's");
            kill(my.opts.clone(), victim.id(), SystemTime::now(), None);
            wait().await;
            assert!(victim.ping().await.is_err());
        });
    }
}
