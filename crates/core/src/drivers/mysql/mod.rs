//! The MySQL driver (MariaDB speaks the same protocol).

pub(crate) mod explain;
pub(crate) mod schema;
pub(crate) mod structure;

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use mysql_async::prelude::Queryable as _;
use mysql_async::{ClientIdentity, Conn, Opts, OptsBuilder, SslOpts, Value};
use tokio::sync::Mutex;

use crate::check::CheckError;
use crate::mask::{self, Origin, Rule};
use crate::connections::{ServerSettings, SslMode};
use crate::query::{Interrupt, Query, RT, Sink};
use crate::tls::Trust;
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
    masks: Arc<[Rule]>,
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
        let result = Self::connect(Opts::from(opts.ssl_opts(ssl))).await;
        let mut mysql = match result {
            // Prefer: a server without TLS gets a plain connection.
            Err(e) if s.ssl_mode == SslMode::Prefer && e.contains("TLS") && e.contains("not support") => Self::connect(Opts::from(plain)).await?,
            other => other?,
        };
        mysql.tunnel = tunnel;
        mysql.password_command = s.password_command.clone();
        mysql.read_only = read_only;
        Ok(mysql)
    }

    async fn connect(opts: Opts) -> Result<Mysql, String> {
        let task = RT.spawn(async move {
            let conn = Conn::new(opts.clone()).await.map_err(err)?;
            Ok(Mysql {
                id: conn.id(),
                conn: Arc::new(Mutex::new(conn)),
                opts,
                tunnel: None,
                password_command: None,
                read_only: false,
                closed: Arc::new(AtomicBool::new(false)),
                masks: Arc::default(),
            })
        });
        task.await.map_err(|e| e.to_string())?
    }

    /// Connects with a `mysql://user:password@host:port/database` URL, without TLS.
    pub async fn connect_url(url: &str) -> Result<Mysql, String> {
        Self::connect(Opts::from_url(url).map_err(|e| e.to_string())?).await
    }

    /// Marks the columns `rules` cover as masked in every result, here and on
    /// connections opened from this one.
    pub(crate) fn with_masks(mut self, rules: &[Rule]) -> Self {
        self.masks = rules.into();
        self
    }

    /// Another connection to the same server, as the same user.
    pub async fn reconnect(&self) -> Result<Mysql, String> {
        let mut opts = OptsBuilder::from_opts(self.opts.clone());
        if let Some(command) = &self.password_command {
            let command = command.clone();
            let password = RT.spawn_blocking(move || auth::run_password_command(&command)).await.map_err(|e| e.to_string())??;
            opts = opts.pass(Some(password));
        }
        let mut mysql = Self::connect(Opts::from(opts)).await?;
        mysql.tunnel = self.tunnel.clone();
        mysql.password_command = self.password_command.clone();
        mysql.read_only = self.read_only;
        mysql.masks = self.masks.clone();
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

    /// Runs `sql`, several statements, as one transaction. Statements such as
    /// `create table` commit on their own in MySQL, so only data changes undo.
    pub(crate) async fn execute_atomically(&self, sql: String) -> Result<(), String> {
        let this = self.clone();
        RT.spawn(async move {
            let mut conn = this.conn.lock().await;
            conn.query_drop("start transaction").await.map_err(|e| this.note(e))?;
            match conn.query_drop(sql).await {
                Ok(()) => conn.query_drop("commit").await.map_err(|e| this.note(e)),
                Err(e) => {
                    let _ = conn.query_drop("rollback").await;
                    Err(this.note(e))
                }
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
    pub(crate) async fn rolled_back(&self, sql: String) -> Result<Vec<String>, String> {
        let this = self.clone();
        RT.spawn(async move {
            let mut conn = this.conn.lock().await;
            conn.query_drop("start transaction").await.map_err(|e| this.note(e))?;
            let result = conn.query::<Option<String>, _>(sql).await;
            let _ = conn.query_drop("rollback").await;
            Ok(result.map_err(|e| this.note(e))?.into_iter().flatten().collect())
        })
        .await
        .map_err(|e| e.to_string())?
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
        let (mut sink, events, stop) = Sink::new();
        let this = self.clone();
        let text = sql.clone();
        // The stream is driven by RT; this thread only blocks on the bounded
        // channel when the UI falls behind, which a runtime worker must not do.
        thread::spawn(move || {
            let result = RT.block_on(async {
                let mut conn = this.conn.lock().await;
                let origins = if this.masks.is_empty() { None } else { Origins::load(&mut conn, &this.masks, &sql).await? };
                if read_only {
                    // Preparing refuses more than one statement.
                    let stmt = conn.prep(&sql).await?;
                    conn.close(stmt).await?;
                    conn.query_drop("start transaction read only").await?;
                }
                let result = async {
                    let mut result = conn.query_iter(sql).await?;
                    // A statement without rows has already reported its count.
                    let (mut rows, mut affected, mut has_columns) = (0u64, result.affected_rows(), false);
                    while !result.is_empty() {
                        let columns = result.columns().unwrap_or_default();
                        let kinds: Vec<Cell> = columns.iter().map(cell).collect();
                        if !columns.is_empty() {
                            has_columns = true;
                            let columns: Vec<mask::Column> = columns.iter().map(|c| (c.name_str().into_owned(), origins.as_ref().and_then(|o| o.of(c)))).collect();
                            let masked = mask::masked(&this.masks, &text, &columns);
                            if !sink.columns(columns.into_iter().map(|(name, _)| name).collect(), masked) {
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
                    }
                    // A later statement's error is held back for the next query
                    // unless it's asked for.
                    result.drop_result().await?;
                    Ok::<_, mysql_async::Error>(if has_columns { rows } else { affected })
                }
                .await;
                if read_only {
                    let _ = conn.query_drop("rollback").await;
                }
                result
            });
            let result = result.map_err(|e| this.note(e));
            let at = result.as_ref().err().and_then(|m| position(m, &text));
            sink.finish(result, at);
        });
        Query { events, stop, interrupt: Interrupt::Mysql(self.opts.clone(), self.id) }
    }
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
pub(crate) fn cancel(opts: Opts, id: u32) {
    RT.spawn(async move {
        if let Ok(mut conn) = Conn::new(opts).await {
            let _ = conn.query_drop(format!("kill query {id}")).await;
            let _ = conn.disconnect().await;
        }
    });
}

/// What it takes to trust the origins MySQL reports for a query's columns.
struct Origins {
    /// Every view's schema and name, in lowercase: MySQL gives a view's columns
    /// the view as their table, without saying it's one.
    views: HashSet<(String, String)>,
}

impl Origins {
    /// `None` when the origins of `sql`'s columns can't be trusted: with a nested
    /// query, a column's original name is the one that query gave it.
    async fn load(conn: &mut Conn, masks: &[Rule], sql: &str) -> mysql_async::Result<Option<Self>> {
        let sql = sql.to_lowercase();
        if mask::count_word(&sql, "select") + mask::count_word(&sql, "table") > 1 || mask::is_indirect(&sql) {
            return Ok(None);
        }
        // Only when it matters: any query resets `row_count()` and `show warnings`.
        let views = match mask::may_name(masks, &sql) {
            true => conn.query("select lower(table_schema), lower(table_name) from information_schema.views").await?,
            false => vec![],
        };
        Ok(Some(Self { views: views.into_iter().collect() }))
    }

    /// The table column `c` shows; `None` when it's computed.
    fn of(&self, c: &mysql_async::Column) -> Option<Origin> {
        let (schema, table, column) = (c.schema_str().into_owned(), c.org_table_str().into_owned(), c.org_name_str().into_owned());
        if [&schema, &table, &column].iter().any(|s| s.is_empty()) {
            return None;
        }
        let view = self.views.contains(&(schema.to_lowercase(), table.to_lowercase()));
        Some(Origin { schema, table, column, view })
    }
}
