//! The Postgres driver.

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;
mod wire;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use tokio::task::AbortHandle;

use crate::check::CheckError;
use crate::query::{Interrupt, Owner, Query, RT, Sink, Stopper, Turn};
use crate::tls::{ClientCert, Tls, Trust, tls};
use crate::connections::{ServerSettings, SslMode};
use crate::transaction::{CANCELED, Step, Tracker, Transaction};
use crate::{auth, ssh, timeout};

/// Postgres reports a 1-based character position; turn it into a byte offset.
fn pg_position(e: &tokio_postgres::Error, sql: &str) -> Option<usize> {
    use tokio_postgres::error::ErrorPosition;
    let Some(ErrorPosition::Original(n)) = e.as_db_error()?.position() else { return None };
    let n = (*n as usize).checked_sub(1)?;
    sql.char_indices().map(|(i, _)| i).chain([sql.len()]).nth(n)
}

/// Whether a cancel stopped it.
fn interrupted(e: &tokio_postgres::Error) -> bool {
    e.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED)
}

/// Server errors carry severity, message, detail and hint; the plain
/// `Display` of `tokio_postgres::Error` says only "db error".
pub(crate) fn pg_err(e: tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        return db.to_string();
    }
    let msg = match std::error::Error::source(&e) {
        Some(src) => format!("{e}: {src}"),
        None => e.to_string(),
    };
    if msg.contains("invalid peer certificate") {
        return format!(
            "{msg}\nThe server's certificate isn't trusted. Under Server certificate, choose \
             its certificate file, or turn off certificate checks."
        );
    }
    msg
}

/// An open Postgres connection. Cheap to clone; queries run one at a time.
#[derive(Clone)]
pub struct Pg {
    client: Arc<tokio_postgres::Client>,
    tls: Tls,
    /// Kept to open more connections like this one (password included, in memory only).
    config: Arc<tokio_postgres::Config>,
    /// The SSH forwarding the connections go through, kept open while any use it.
    tunnel: Option<Arc<ssh::Tunnel>>,
    password_command: Option<String>,
    /// Held by whatever is using the connection, so nothing runs in between.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// See [`crate::Session::with_timeout`].
    pub(crate) limit: Option<Duration>,
    /// The task that reads and writes for the connection; it closes without it.
    link: AbortHandle,
    pub(crate) tx: Tracker,
    /// Set once nobody holds the session, see [`Owner`]; None in its own threads.
    gone: Arc<AtomicBool>,
    owner: Option<Arc<Owner>>,
}

const READ_ONLY: &str = "-c default_transaction_read_only=on";

impl Pg {
    /// Prepares `sql` without running it: the server parses it and checks names
    /// and types. Err is the server's message and where in `sql` it points.
    pub(crate) async fn check(&self, sql: String) -> Result<(), CheckError> {
        use tokio_postgres::error::SqlState;
        let (client, turn) = (self.client.clone(), self.turn.clone());
        RT.spawn(async move {
            let _turn = turn.lock().await;
            // Dropping the statement closes it on the server.
            client.prepare(&sql).await.map(drop).map_err(|e| {
                let missing = [SqlState::UNDEFINED_TABLE, SqlState::UNDEFINED_COLUMN, SqlState::INVALID_SCHEMA_NAME];
                let missing = e.code().is_some_and(|c| missing.contains(c));
                CheckError { at: pg_position(&e, &sql), message: pg_err(e), missing }
            })
        })
        .await
        .map_err(|e| CheckError { message: e.to_string(), at: None, missing: false })?
    }

    /// The databases on the server this user can connect to.
    pub(crate) async fn databases(&self) -> Result<Vec<String>, String> {
        let rs = crate::schema::collect(self.query(
            "select datname from pg_database where datallowconn and not datistemplate and has_database_privilege(datname, 'connect') order by datname".into(),
        ))
        .await?;
        Ok((0..rs.rows()).filter_map(|r| rs.get(r, 0).map(String::from)).collect())
    }

    /// Connects with saved settings: the password from the command, else
    /// `password`, else `~/.pgpass`; through the SSH tunnel if there is one
    /// (`ssh_secret` is its key's passphrase or password). With `read_only` the
    /// server refuses writes. Awaitable from any executor.
    pub async fn open(s: &ServerSettings, password: Option<String>, ssh_secret: Option<String>, read_only: bool) -> Result<Pg, String> {
        let mut config = tokio_postgres::Config::new();
        config.host(&s.host).user(&s.user).ssl_mode(match s.ssl_mode {
            SslMode::Disable => tokio_postgres::config::SslMode::Disable,
            SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
            SslMode::Require => tokio_postgres::config::SslMode::Require,
        });
        if !s.database.is_empty() {
            config.dbname(&s.database);
        }
        if read_only {
            // Every transaction starts read-only. On the server, so it holds for
            // scripts and for each new tab's connection (they reuse this config).
            config.options(READ_ONLY);
        }
        let password = match &s.password_command {
            Some(command) => {
                let command = command.clone();
                let run = crate::query::RT.spawn_blocking(move || crate::auth::run_password_command(&command));
                Some(run.await.map_err(|e| e.to_string())??)
            }
            None => password.or_else(|| {
                let database = if s.database.is_empty() { &s.user } else { &s.database };
                crate::auth::pgpass(&crate::auth::pgpass_path(), &s.host, s.port, database, &s.user)
            }),
        };
        if let Some(pw) = password {
            config.password(pw);
        }
        let client = s.client_cert.as_ref();
        let pg = match &s.ssh {
            Some(tunnel) => {
                let tunnel = ssh::open(tunnel, ssh_secret, s.host.clone(), s.port).await?;
                Pg::connect_via(config, &s.trust, client, tunnel).await
            }
            None => Pg::connect_tls(config.port(s.port).clone(), &s.trust, client).await,
        };
        let pg = pg.map_err(|e| match e.contains("password missing") {
            true => format!("The server wants a password. Enter it, or add a line for it to {} (readable only by you).", crate::auth::pgpass_path().display()),
            false => e,
        })?;
        Ok(pg.with_password_command(s.password_command.clone()))
    }

    /// Whether the server refuses this connection's writes, see [`Pg::open`].
    /// The database connected to; Postgres defaults it to the user's name.
    pub fn database(&self) -> String {
        self.config.get_dbname().or(self.config.get_user()).unwrap_or("postgres").to_string()
    }

    pub fn is_read_only(&self) -> bool {
        self.config.get_options() == Some(READ_ONLY)
    }

    /// Connects using TLS when the config's `sslmode` allows it (`prefer`, the
    /// default, or `require`). Awaitable from any executor.
    pub async fn connect(config: tokio_postgres::Config, trust: &Trust) -> Result<Pg, String> {
        Self::connect_tls(config, trust, None).await
    }

    /// Like [`Pg::connect`], presenting `client` when the server asks for a certificate.
    pub async fn connect_tls(config: tokio_postgres::Config, trust: &Trust, client: Option<&ClientCert>) -> Result<Pg, String> {
        Self::connect_with(Arc::new(config), tls(trust, client)?, None).await
    }

    /// Runs `command` for the password of each later connection (new tabs): tokens
    /// such as cloud IAM ones expire, so the first one can't be reused.
    pub fn with_password_command(mut self, command: Option<String>) -> Self {
        self.password_command = command;
        self
    }

    /// Another connection to the same server, as the same user.
    pub async fn reconnect(&self) -> Result<Pg, String> {
        self.reconnect_to(None).await
    }

    /// Another connection like this one, to `database` on the same server if given.
    pub async fn reconnect_to(&self, database: Option<&str>) -> Result<Pg, String> {
        let mut config = (*self.config).clone();
        if let Some(command) = &self.password_command {
            let command = command.clone();
            let password = RT.spawn_blocking(move || auth::run_password_command(&command)).await.map_err(|e| e.to_string())??;
            config.password(password);
        }
        if let Some(database) = database {
            config.dbname(database);
        }
        let config = Arc::new(config);
        let mut pg = Self::connect_with(config, self.tls.clone(), self.tunnel.clone()).await?;
        pg.password_command = self.password_command.clone();
        pg.limit = self.limit;
        Ok(pg)
    }

    /// Connects through `tunnel`: TCP to its local port, TLS still checked against the config's host.
    /// `config` must have no port: `port()` adds to a list, so it would hold two.
    pub async fn connect_via(
        mut config: tokio_postgres::Config,
        trust: &Trust,
        client: Option<&ClientCert>,
        tunnel: ssh::Tunnel,
    ) -> Result<Pg, String> {
        config.hostaddr(std::net::Ipv4Addr::LOCALHOST.into()).port(tunnel.port);
        Self::connect_with(Arc::new(config), tls(trust, client)?, Some(Arc::new(tunnel))).await
    }

    async fn connect_with(config: Arc<tokio_postgres::Config>, tls: Tls, tunnel: Option<Arc<ssh::Tunnel>>) -> Result<Pg, String> {
        let task = RT.spawn(async move {
            let tx = Tracker::default();
            #[cfg(unix)]
            if let Some(path) = wire::unix_socket(&config) {
                if config.get_ssl_mode() == tokio_postgres::config::SslMode::Require {
                    return Err("error performing TLS handshake: server does not support TLS over a Unix socket".into());
                }
                let stream = wire::connect_unix(&path, tx.clone()).await.map_err(|e| format!("error connecting to server: {e}"))?;
                let mut plain = (*config).clone();
                plain.ssl_mode(tokio_postgres::config::SslMode::Disable);
                let (client, conn) = plain.connect_raw(stream, tokio_postgres::NoTls).await.map_err(pg_err)?;
                return Ok(Pg::new(client, drive(conn), tls, config, tunnel, tx));
            }
            let connector = wire::Connector::new(tls.clone(), &config, tx.clone());
            let (client, conn) = wire::config(&config).connect(connector).await.map_err(pg_err)?;
            Ok(Pg::new(client, drive(conn), tls, config, tunnel, tx))
        });
        task.await.map_err(|e| e.to_string())?
    }

    fn new(
        client: tokio_postgres::Client,
        link: AbortHandle,
        tls: Tls,
        config: Arc<tokio_postgres::Config>,
        tunnel: Option<Arc<ssh::Tunnel>>,
        tx: Tracker,
    ) -> Pg {
        let (gone, turn) = (Arc::<AtomicBool>::default(), Arc::<tokio::sync::Mutex<()>>::default());
        let mut pg = Pg { client: Arc::new(client), tls, config, tunnel, password_command: None, turn, limit: None, link, tx, gone, owner: None };
        let (canceler, turn) = (pg.canceler(), pg.turn.clone());
        pg.owner = Some(Owner::new(pg.gone.clone(), move || {
            // Idle, it closes by itself. A server waiting for a lock doesn't
            // notice a closed connection, so it's told as well.
            if turn.try_lock().is_err() {
                canceler.cancel();
                canceler.disconnect();
            }
        }));
        pg
    }

    /// Connects with a `postgres://` URL and the system's trusted CAs.
    pub async fn connect_url(url: &str) -> Result<Pg, String> {
        let config = url.parse().map_err(pg_err)?;
        Self::connect(config, &Trust::System).await
    }

    /// Runs `sql`, several statements, all or none. Inside an open transaction
    /// they stay uncommitted with the rest of it. Awaitable from any executor.
    pub(crate) async fn execute_atomically(&self, sql: String, before: Transaction) -> Result<(), String> {
        self.within(sql, before, true, Arc::default()).await.map(drop)
    }

    /// The first column of `sql`'s last row, undoing whatever it did: for EXPLAIN
    /// ANALYZE, which runs the statement.
    pub(crate) async fn rolled_back(&self, sql: String, stopper: &Stopper) -> Result<Option<String>, String> {
        let messages = self.within(sql, self.tx.get(), false, stopper.turn.clone()).await?;
        Ok(messages.iter().rev().find_map(|m| match m {
            tokio_postgres::SimpleQueryMessage::Row(row) => Some(row.get(0)?.to_string()),
            _ => None,
        }))
    }

    /// Runs `sql` in a transaction, or in part of the one open now, keeping what
    /// it did if it succeeds and `keep` says so. A task of its own: it finishes,
    /// undo included, even if the caller stops waiting. A cancel through `turn`
    /// only ever reaches `sql` itself.
    async fn within(&self, sql: String, before: Transaction, keep: bool, turn: Arc<Turn>) -> Result<Vec<tokio_postgres::SimpleQueryMessage>, String> {
        let this = Pg { owner: None, ..self.clone() };
        RT.spawn(async move {
            let Some(_held) = turn.wait(&this.turn).await else { return Err(CANCELED.into()) };
            let (client, now) = (&this.client, this.tx.get());
            before.check_same(&now)?;
            if !now.is_open() {
                // Several statements in one simple query run as a single transaction,
                // and roll back together on error, leaving the connection clean.
                let sql = if keep { sql } else { format!("{sql};\nrollback") };
                return this.limited(&turn, None, &sql).await;
            }
            let step = Step::new();
            let result = this.limited(&turn, Some(&step.begin()), &sql).await;
            let end = if keep && result.is_ok() { step.release() } else { format!("{}; {}", step.undo(), step.release()) };
            match turn.clock.clean_up(this.limit, client.batch_execute(&end)).await {
                Some(ended) => result.and_then(|messages| ended.map(|()| messages).map_err(pg_err)),
                None => Err(turn.failure(close(client, &this.link).await, false)),
            }
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Runs `first`, if any, and then `sql` within the time limit. Only `sql` is
    /// interrupted: stopping a savepoint would fail the open transaction. If
    /// `first` takes too long, the connection is closed.
    async fn limited(&self, turn: &Arc<Turn>, first: Option<&str>, sql: &str) -> Result<Vec<tokio_postgres::SimpleQueryMessage>, String> {
        let watch = timeout::watch(turn, &self.interrupt(), self.limit);
        let result = async {
            if let Some(first) = first {
                self.client.batch_execute(first).await?;
            }
            if !turn.start() || self.gone.load(Ordering::SeqCst) {
                return Ok(None);
            }
            self.client.simple_query(sql).await.map(Some)
        }
        .await;
        drop(watch);
        turn.end().await;
        match result {
            Ok(Some(messages)) if !turn.stopped() => Ok(messages),
            Ok(_) => Err(CANCELED.into()),
            Err(e) => {
                let stopped = interrupted(&e);
                Err(turn.failure(pg_err(e), stopped))
            }
        }
    }

    /// Cancels the query running on this connection, from another one.
    pub(crate) fn canceler(&self) -> Canceler {
        Canceler {
            token: self.client.cancel_token(),
            tls: self.tls.clone(),
            config: self.config.clone(),
            link: self.link.clone(),
            tunnel: self.tunnel.clone(),
        }
    }

    pub(crate) fn interrupt(&self) -> Arc<Interrupt> {
        Arc::new(Interrupt::Pg(Box::new(self.canceler())))
    }

    /// Streams `sql` over the simple (text) protocol: cells arrive as text,
    /// ready to display, with no per-type decoding.
    pub fn query(&self, sql: String) -> Query {
        self.run(sql, false)
    }

    /// Like [`Pg::query`], for one statement that can't change anything: it runs
    /// in a read-only transaction that is always rolled back. More than one
    /// statement is refused, so none of them can end that transaction early.
    pub fn query_read_only(&self, sql: String) -> Query {
        self.run(sql, true)
    }

    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    fn run(&self, sql: String, read_only: bool) -> Query {
        let (mut sink, events, turn) = Sink::new();
        let (client, connection, this_turn) = (self.client.clone(), self.turn.clone(), turn.clone());
        let (gone, interrupt) = (self.gone.clone(), self.interrupt());
        let (stop, limit, link) = (interrupt.clone(), self.limit, self.link.clone());
        // The stream is driven by RT; this thread only blocks on the bounded
        // channel when the UI falls behind, which a runtime worker must not do.
        thread::spawn(move || {
            let result = RT.block_on(async {
                use futures_util::StreamExt;
                use tokio_postgres::SimpleQueryMessage::*;
                let Some(_held) = sink.wait(&connection, &gone).await else { return Ok(0) };
                let watch = timeout::watch(&this_turn, &stop, limit);
                let mut began = false;
                let result = async {
                    if read_only {
                        // Preparing refuses more than one statement. The `select 1` takes the
                        // snapshot, after which `set transaction read write` is an error.
                        client.prepare(&sql).await?;
                        client.batch_execute("begin transaction read only; select 1").await?;
                        began = true;
                    }
                    if sink.stopped() {
                        return Ok(0);
                    }
                    let stream = client.simple_query_raw(&sql).await?;
                    futures_util::pin_mut!(stream);
                    let (mut rows, mut affected, mut has_columns) = (0u64, 0u64, false);
                    while let Some(msg) = stream.next().await {
                        let msg = match msg {
                            Ok(msg) => msg,
                            Err(e) => {
                                // The transaction's state comes right after the error.
                                let _ = stream.next().await;
                                return Err(e);
                            }
                        };
                        match msg {
                            CommandComplete(n) => affected = n,
                            RowDescription(cols) => {
                                has_columns = true;
                                if !sink.columns(cols.iter().map(|c| c.name().to_owned()).collect()) {
                                    break;
                                }
                            }
                            Row(row) => {
                                for i in 0..row.len() {
                                    sink.chunk.push(row.get(i));
                                }
                                rows += 1;
                                if !sink.row_done() {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    if sink.unwanted() {
                        // Read to the end, dropping the rows: only then has the
                        // server said what became of the transaction.
                        while let Some(msg) = stream.next().await {
                            if msg.is_err() {
                                let _ = stream.next().await;
                                break;
                            }
                        }
                    }
                    Ok::<_, tokio_postgres::Error>(if has_columns { rows } else { affected })
                }
                .await;
                drop(watch);
                this_turn.end().await;
                if began && this_turn.clock.clean_up(limit, client.batch_execute("rollback")).await.is_none() {
                    close(&client, &link).await;
                }
                result
            });
            let at = result.as_ref().err().and_then(|e| pg_position(e, &sql));
            let code = result.as_ref().err().and_then(|e| e.code()).map(|c| c.code().to_string());
            sink.interrupted = result.as_ref().is_err_and(interrupted);
            sink.finish(result.map_err(pg_err), at, code);
        });
        Query { events, stopper: Stopper { turn, interrupt }, _owner: self.owner.clone() }
    }
}

/// What stops a query from outside its connection.
pub(crate) struct Canceler {
    token: tokio_postgres::CancelToken,
    tls: Tls,
    config: Arc<tokio_postgres::Config>,
    link: AbortHandle,
    /// Open until the server has been told.
    tunnel: Option<Arc<ssh::Tunnel>>,
}

impl Canceler {
    /// Closes the connection from this end, for a server that doesn't answer.
    pub(crate) fn disconnect(&self) {
        self.link.abort();
    }

    pub(crate) fn cancel(&self) -> tokio::task::JoinHandle<()> {
        let (token, config, tunnel) = (self.token.clone(), self.config.clone(), self.tunnel.clone());
        let connector = wire::Connector::new(self.tls.clone(), &config, Tracker::default());
        RT.spawn(async move {
            let _tunnel = tunnel;
            #[cfg(unix)]
            if let Some(path) = wire::unix_socket(&config) {
                if let Ok(stream) = tokio::net::UnixStream::connect(path).await {
                    let _ = token.cancel_query_raw(stream, tokio_postgres::NoTls).await;
                }
                return;
            }
            let _ = token.cancel_query(connector).await;
        })
    }
}

/// Closes a connection that stopped answering, and returns once it is, with the
/// error that whatever runs there now gets.
async fn close(client: &tokio_postgres::Client, link: &AbortHandle) -> String {
    link.abort();
    client.batch_execute("").await.err().map_or_else(String::new, pg_err)
}

/// Reads and writes for the connection until it closes, or until aborted.
fn drive<S, T>(conn: tokio_postgres::Connection<S, T>) -> AbortHandle
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    T: tokio_postgres::tls::TlsStream + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            eprintln!("postgres connection closed: {e}");
        }
    })
    .abort_handle()
}
