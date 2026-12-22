//! The Postgres driver.

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;

use crate::check::CheckError;
use crate::mask::{self, Origin, Rule};
use crate::query::{Interrupt, Query, RT, Sink};
use crate::tls::{ClientCert, Tls, Trust, tls};
use crate::connections::{ServerSettings, SslMode};
use crate::{auth, ssh};

/// Postgres reports a 1-based character position; turn it into a byte offset.
fn pg_position(e: &tokio_postgres::Error, sql: &str) -> Option<usize> {
    use tokio_postgres::error::ErrorPosition;
    let Some(ErrorPosition::Original(n)) = e.as_db_error()?.position() else { return None };
    let n = (*n as usize).checked_sub(1)?;
    sql.char_indices().map(|(i, _)| i).chain([sql.len()]).nth(n)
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
    masks: Arc<[Rule]>,
}

const READ_ONLY: &str = "-c default_transaction_read_only=on";

impl Pg {
    /// Prepares `sql` without running it: the server parses it and checks names
    /// and types. Err is the server's message and where in `sql` it points.
    pub(crate) async fn check(&self, sql: String) -> Result<(), CheckError> {
        use tokio_postgres::error::SqlState;
        let client = self.client.clone();
        RT.spawn(async move {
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
        Self::connect_with(Arc::new(config), tls(trust, client)?).await
    }

    /// Runs `command` for the password of each later connection (new tabs): tokens
    /// such as cloud IAM ones expire, so the first one can't be reused.
    pub fn with_password_command(mut self, command: Option<String>) -> Self {
        self.password_command = command;
        self
    }

    /// Marks the columns `rules` cover as masked in every result, here and on
    /// connections opened from this one.
    pub(crate) fn with_masks(mut self, rules: &[Rule]) -> Self {
        self.masks = rules.into();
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
        let mut pg = Self::connect_with(config, self.tls.clone()).await?;
        pg.tunnel = self.tunnel.clone();
        pg.password_command = self.password_command.clone();
        pg.masks = self.masks.clone();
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
        let mut pg = Self::connect_tls(config, trust, client).await?;
        pg.tunnel = Some(Arc::new(tunnel));
        Ok(pg)
    }

    async fn connect_with(config: Arc<tokio_postgres::Config>, tls: Tls) -> Result<Pg, String> {
        let task = RT.spawn(async move {
            let (client, conn) = config.connect(tls.clone()).await.map_err(pg_err)?;
            tokio::spawn(async move {
                if let Err(e) = conn.await {
                    eprintln!("postgres connection closed: {e}");
                }
            });
            Ok(Pg { client: Arc::new(client), tls, config, tunnel: None, password_command: None, masks: Arc::default() })
        });
        task.await.map_err(|e| e.to_string())?
    }

    /// Connects with a `postgres://` URL and the system's trusted CAs.
    pub async fn connect_url(url: &str) -> Result<Pg, String> {
        let config = url.parse().map_err(pg_err)?;
        Self::connect(config, &Trust::System).await
    }

    /// Runs `sql`, several statements, as one transaction. Awaitable from any executor.
    pub(crate) async fn execute_atomically(&self, sql: String) -> Result<(), String> {
        // Several statements in one simple query run as a single transaction,
        // and roll back together on error, leaving the connection clean.
        let client = self.client.clone();
        RT.spawn(async move { client.simple_query(&sql).await.map(|_| ()).map_err(pg_err) }).await.map_err(|e| e.to_string())?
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
        let (mut sink, events, stop) = Sink::new();
        let (client, masks) = (self.client.clone(), self.masks.clone());
        // The stream is driven by RT; this thread only blocks on the bounded
        // channel when the UI falls behind, which a runtime worker must not do.
        thread::spawn(move || {
            let result = RT.block_on(async {
                use futures_util::StreamExt;
                use tokio_postgres::SimpleQueryMessage::*;
                let origins = if masks.is_empty() { vec![] } else { origins(&client, &sql).await? };
                if read_only {
                    // Preparing refuses more than one statement. The `select 1` takes the
                    // snapshot, after which `set transaction read write` is an error.
                    client.prepare(&sql).await?;
                    client.batch_execute("begin transaction read only; select 1").await?;
                }
                let result = async {
                    let stream = client.simple_query_raw(&sql).await?;
                    futures_util::pin_mut!(stream);
                    let (mut rows, mut affected, mut has_columns) = (0u64, 0u64, false);
                    while let Some(msg) = stream.next().await {
                        match msg? {
                            CommandComplete(n) => affected = n,
                            RowDescription(cols) => {
                                has_columns = true;
                                let columns: Vec<mask::Column> =
                                    cols.iter().enumerate().map(|(i, c)| (c.name().to_owned(), origins.get(i).cloned().flatten())).collect();
                                let masked = mask::masked(&masks, &sql, &columns);
                                if !sink.columns(columns.into_iter().map(|(name, _)| name).collect(), masked) {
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
                    Ok::<_, tokio_postgres::Error>(if has_columns { rows } else { affected })
                }
                .await;
                if read_only {
                    let _ = client.batch_execute("rollback").await;
                }
                result
            });
            let at = result.as_ref().err().and_then(|e| pg_position(e, &sql));
            sink.finish(result.map_err(pg_err), at);
        });
        Query { events, stop, interrupt: Interrupt::Pg(self.client.cancel_token(), self.tls.clone()) }
    }
}


/// Where each of the statement's columns comes from. Query results don't say
/// over the simple protocol, but preparing the statement does. Several
/// statements can't be prepared, and trying would abort an open transaction,
/// so theirs stay unknown; so does any with a `;` inside it.
async fn origins(client: &tokio_postgres::Client, sql: &str) -> Result<Vec<Option<Origin>>, tokio_postgres::Error> {
    if sql.trim_end().trim_end_matches(';').contains(';') {
        return Ok(vec![]);
    }
    let statement = client.prepare(sql).await?;
    let ids: Vec<_> = statement.columns().iter().map(|c| c.table_oid().zip(c.column_id())).collect();
    let mut tables: Vec<String> = ids.iter().flatten().map(|(oid, _)| oid.to_string()).collect();
    tables.sort_unstable();
    tables.dedup();
    if tables.is_empty() {
        return Ok(vec![None; ids.len()]);
    }
    let rows = client
        .simple_query(&format!(
            "select c.oid, a.attnum, n.nspname, c.relname, a.attname, c.relkind in ('v', 'm') \
             from pg_catalog.pg_class c join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
             join pg_catalog.pg_attribute a on a.attrelid = c.oid where c.oid in ({})",
            tables.join(", ")
        ))
        .await?;
    let mut names = HashMap::new();
    for row in &rows {
        let tokio_postgres::SimpleQueryMessage::Row(row) = row else { continue };
        let text = |i| row.get(i).unwrap_or_default();
        let origin = Origin { schema: text(2).into(), table: text(3).into(), column: text(4).into(), view: text(5) == "t" };
        names.insert((text(0).to_string(), text(1).to_string()), origin);
    }
    Ok(ids.into_iter().map(|id| id.and_then(|(oid, n)| names.get(&(oid.to_string(), n.to_string())).cloned())).collect())
}
