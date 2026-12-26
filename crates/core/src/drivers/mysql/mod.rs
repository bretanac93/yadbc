//! The MySQL driver (MariaDB speaks the same protocol).

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use mysql_async::prelude::{FromRow, Queryable as _};
use mysql_async::{ClientIdentity, Conn, Opts, OptsBuilder, SslOpts, Value};
use tokio::sync::Mutex;

use crate::check::CheckError;
use crate::connections::{ServerSettings, SslMode};
use crate::mask::{self, Catalog, Known, Masks, Name, Rule, Statement};
use crate::query::{Interrupt, Owner, Query, RT, Sink, Stopper, Turn};
use crate::timeout::{PROBE_AFTER, REACH_WITHIN};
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
            let conn = log_in(&opts).await.map_err(err)?;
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
            let known = match self.conn.lock().await.as_mut() {
                Some(conn) => load(conn, &self.masks.rules).await.map_err(err),
                None => Err(err(gone())),
            };
            self.masks.set(changes, known);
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
            let mut slot = aside.conn.lock().await;
            let conn = slot.as_mut().ok_or("the connection closed")?;
            self.masks.set(changes, load(conn, &self.masks.rules).await.map_err(err));
            Ok::<_, String>(())
        };
        match tokio::time::timeout(mask::refresh_within(self.limit), refresh).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("Couldn't load masking information: {e}"),
            Err(_) => eprintln!("Timed out loading masking information."),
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
            let ended = if keep && !joins { Some(finish.await) } else { turn.clock.clean_up(this.limit, &this.interrupt(), finish).await };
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

    /// The rows of `sql`'s first result, read inside a transaction
    /// that is always rolled back: for EXPLAIN ANALYZE, which runs the statement.
    pub(crate) async fn rolled_back<T: FromRow + Send + 'static>(&self, sql: String, stopper: &Stopper) -> Result<Vec<T>, String> {
        self.within(|conn| conn.query::<T, _>(sql), self.tx.get(), false, stopper.turn.clone()).await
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
                let before = this.tx.get();
                let (mut began, mut masking) = (false, None);
                let work = async {
                    if this.has_masks() {
                        let read = Statement::read(&text);
                        this.catch_up().await;
                        // A procedure may make one too.
                        if ["temporary", "call", "execute"].iter().any(|w| read.words.contains(*w)) {
                            this.temporary.store(true, Ordering::Relaxed);
                        }
                        let temporary = this.temporary.load(Ordering::Relaxed);
                        let indirect = read.uncertain;
                        let read = Statement { uncertain: indirect || temporary, ..read };
                        masking = Some(Masking { read, known: this.masks.known(), indirect, temporary });
                    }
                    if read_only {
                        // Preparing refuses more than one statement.
                        let stmt = conn.prep(&sql).await?;
                        conn.close(stmt).await?;
                        conn.query_drop("start transaction read only").await?;
                        began = true;
                    }
                    // Stopped, out of time, or the tab closed, during the work above.
                    if sink.too_late(&this.gone) {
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
                            if !sink.columns(columns.iter().map(|c| c.name_str().into_owned()).collect(), masked, columns.iter().map(data_type).collect()) {
                                return Ok(rows);
                            }
                        }
                        while let Some(row) = result.next().await? {
                            for (i, &kind) in kinds.iter().enumerate() {
                                match (row.as_ref(i), kind) {
                                    (None | Some(Value::NULL), _) => sink.chunk.push(None),
                                    (Some(Value::Bytes(b)), Cell::Binary) => sink.chunk.push_size(b.len()),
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
                if masking.is_some_and(|m: Masking| m.read.changes_schema()) {
                    this.masks.changed();
                }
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
                let answered = this_turn.clock.clean_up(this.limit, &this.interrupt(), clean_up).await.is_some();
                if !answered {
                    this.close(&mut slot);
                }
                // The server says one is open, not that it's another one.
                if before.is_open() && this.tx.get().is_open() && replaces_transaction(&text) {
                    this.tx.begin();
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

/// Whether `sql`, after which a transaction is still open, may have ended the one
/// before: `begin` commits it, and a commit or a rollback can begin the next, also
/// without saying so (`completion_type`). It errs towards yes, which only refuses
/// work meant for the old one.
fn replaces_transaction(sql: &str) -> bool {
    let words: Vec<String> = sql.split(|c: char| !(c.is_alphanumeric() || c == '_')).map(str::to_ascii_lowercase).collect();
    let has = |word: &str| words.iter().any(|w| w == word);
    // `rollback to` a savepoint stays in the same one.
    has("begin") || has("commit") || (has("start") && has("transaction")) || (has("rollback") && !has("to"))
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

/// A result column's type, as far as the server says. Not for the text and blob
/// types: it sends `text`, `longtext` and the rest as one.
fn data_type(c: &mysql_async::Column) -> Option<String> {
    use mysql_async::consts::{ColumnFlags, ColumnType::*};
    let flags = c.flags();
    let binary = c.character_set() == 63;
    let name = match c.column_type() {
        // Both are sent as `char`, with a flag.
        _ if flags.contains(ColumnFlags::ENUM_FLAG) => "enum",
        _ if flags.contains(ColumnFlags::SET_FLAG) => "set",
        MYSQL_TYPE_TINY => "tinyint",
        MYSQL_TYPE_SHORT => "smallint",
        MYSQL_TYPE_INT24 => "mediumint",
        MYSQL_TYPE_LONG => "int",
        MYSQL_TYPE_LONGLONG => "bigint",
        MYSQL_TYPE_FLOAT => "float",
        MYSQL_TYPE_DOUBLE => "double",
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "decimal",
        MYSQL_TYPE_BIT => "bit",
        MYSQL_TYPE_YEAR => return Some("year".into()), // always unsigned, and never called that
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "date",
        MYSQL_TYPE_TIME => "time",
        MYSQL_TYPE_DATETIME => "datetime",
        MYSQL_TYPE_TIMESTAMP => "timestamp",
        MYSQL_TYPE_JSON => "json",
        MYSQL_TYPE_GEOMETRY => "geometry",
        MYSQL_TYPE_STRING => if binary { "binary" } else { "char" },
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => if binary { "varbinary" } else { "varchar" },
        _ => return None,
    };
    let number = matches!(name, "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "float" | "double" | "decimal");
    Some(if number && flags.contains(ColumnFlags::UNSIGNED_FLAG) { format!("{name} unsigned") } else { name.into() })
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

/// Whether the server is still at what connection `id` ran, which it has been
/// told to stop. No if it can't say: the connection is as good as lost then.
pub(crate) async fn is_busy(opts: &Opts, id: u32) -> bool {
    const ANSWER_WITHIN: Duration = Duration::from_secs(10);
    let ask = async {
        let mut conn = log_in(opts).await?;
        let command: Option<String> = conn.query_first(format!("select command from information_schema.processlist where id = {id}")).await?;
        conn.disconnect().await?;
        Ok::<_, mysql_async::Error>(command.is_some_and(|c| c != "Sleep"))
    };
    matches!(tokio::time::timeout(ANSWER_WITHIN, ask).await, Ok(Ok(true)))
}

/// Connects, trying the host's addresses in turn. mysql_async has no connect
/// timeout, and a login may rightly take long (a name lookup on the server, a
/// second factor), so an address is only given up on if it doesn't even accept
/// connections.
async fn log_in(opts: &Opts) -> mysql_async::Result<Conn> {
    use futures_util::future::{Either, select};
    const LONG: Duration = Duration::from_secs(5);
    // The rest of the keepalive settings are the system's.
    let keepalive = opts.tcp_keepalive().unwrap_or(PROBE_AFTER);
    let options = || OptsBuilder::from_opts(opts.clone()).tcp_keepalive(Some(keepalive));
    if opts.socket().is_some() {
        return Conn::new(options()).await;
    }
    let addresses: Vec<_> = tokio::net::lookup_host((opts.ip_or_hostname(), opts.tcp_port())).await?.collect();
    let mut failed = gone();
    for address in &addresses {
        let options = if addresses.len() > 1 { options().resolved_ips(Some(vec![address.ip()])) } else { options() };
        let unreachable = async {
            tokio::time::sleep(LONG).await;
            if let Ok(Ok(_)) = tokio::time::timeout(REACH_WITHIN - LONG, tokio::net::TcpStream::connect(address)).await {
                std::future::pending::<()>().await;
            }
        };
        failed = match select(Conn::new(options), pin!(unreachable)).await {
            Either::Left((Err(e @ mysql_async::Error::Io(_)), _)) => e,
            Either::Left((result, _)) => return result,
            Either::Right(_) => std::io::Error::new(std::io::ErrorKind::TimedOut, "connection timed out").into(),
        };
    }
    Err(failed)
}

/// Runs `sql` on a connection of its own, keeping `tunnel` open until it has.
fn tell(opts: Opts, sql: String, tunnel: Option<Arc<ssh::Tunnel>>) -> tokio::task::JoinHandle<()> {
    RT.spawn(async move {
        let _tunnel = tunnel;
        if let Ok(mut conn) = log_in(&opts).await {
            let _ = conn.query_drop(sql).await;
            let _ = conn.disconnect().await;
        }
    })
}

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
        // Nor does one that ran out of time.
        let slow = Mysql { limit: Some(Duration::from_millis(100)), ..my.clone() };
        slow.masks.changed();
        assert!(matches!(slow.query("insert into yadbc_stop values (1)".into()).events.recv_blocking(), Ok(Event::TimedOut { .. })));
        let rs = RT.block_on(crate::schema::collect(my.query("select count(*) from yadbc_stop".into()))).unwrap();
        assert_eq!(rs.get(0, 0), Some("0"));
        RT.block_on(my.execute_atomically("drop table yadbc_stop".into(), Transaction::default())).unwrap();
    }

    #[test]
    fn a_server_still_at_it_is_busy() {
        let Some(my) = crate::tests::mysql() else { return };
        let busy = || RT.block_on(is_busy(&my.opts, my.id));
        assert!(!busy(), "idle");
        let query = my.query("select sleep(3)".into());
        std::thread::sleep(Duration::from_millis(500));
        assert!(busy());
        assert!(!RT.block_on(is_busy(&my.opts, u32::MAX)), "no such connection");
        RT.block_on(crate::schema::collect(query)).unwrap();
        // Nothing listens there.
        let nowhere = OptsBuilder::from_opts(my.opts.clone()).tcp_port(1).into();
        assert!(!RT.block_on(is_busy(&nowhere, my.id)));
    }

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
