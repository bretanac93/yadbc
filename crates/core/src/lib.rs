//! Query execution and result storage. No UI here, so the app, benches and a
//! future MCP server can all share it.

pub mod auth;
pub mod connections;
pub mod csv;
pub mod edit;
pub mod history;
pub mod params;
pub mod schema;
pub mod scripts;
pub mod settings;
pub mod ssh;

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

pub use async_channel::{Receiver, Sender};

const NULL: u32 = 1 << 31;
const CHUNK_ROWS: usize = 4096;
/// Flush a partial chunk after this long, so slow queries still show rows early.
const FLUSH_EVERY: Duration = Duration::from_millis(30);

/// A block of rows. All cell text lives in one `String`; `ends[i]` is where
/// cell `i` (row-major) ends, with the top bit marking NULL. No per-cell heap
/// allocation.
#[derive(Clone, Default)]
pub struct Chunk {
    cols: usize,
    text: String,
    ends: Vec<u32>,
}

impl Chunk {
    pub fn new(cols: usize) -> Self {
        Self { cols, ..Default::default() }
    }

    pub fn rows(&self) -> usize {
        self.ends.len().checked_div(self.cols).unwrap_or(0)
    }

    pub fn push(&mut self, v: Option<&str>) {
        match v {
            Some(s) => {
                self.text.push_str(s);
                self.end(0)
            }
            None => self.end(NULL),
        }
    }

    fn push_fmt(&mut self, v: impl std::fmt::Display) {
        let _ = write!(self.text, "{v}");
        self.end(0)
    }

    fn end(&mut self, flag: u32) {
        // ponytail: u32 offsets cap a chunk at 2 GiB of text; flushing at
        // CHUNK_ROWS keeps us far below that unless cells are ~500 KB each.
        self.ends.push(self.text.len() as u32 | flag);
    }

    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        let i = row * self.cols + col;
        let end = self.ends[i];
        if end & NULL != 0 {
            return None;
        }
        let start = if i == 0 { 0 } else { self.ends[i - 1] & !NULL };
        Some(&self.text[start as usize..end as usize])
    }

    pub fn heap_bytes(&self) -> usize {
        self.text.capacity() + self.ends.capacity() * 4
    }
}

/// A query result, filled chunk by chunk while the query streams.
#[derive(Clone, Default)]
pub struct ResultSet {
    pub columns: Vec<String>,
    chunks: Vec<Chunk>,
    /// First row index of each chunk, for binary search.
    starts: Vec<usize>,
    rows: usize,
}

impl ResultSet {
    pub fn new(columns: Vec<String>) -> Self {
        Self { columns, ..Default::default() }
    }

    pub fn append(&mut self, chunk: Chunk) {
        self.starts.push(self.rows);
        self.rows += chunk.rows();
        self.chunks.push(chunk);
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        let c = self.starts.partition_point(|&s| s <= row) - 1;
        self.chunks[c].get(row - self.starts[c], col)
    }

    pub fn heap_bytes(&self) -> usize {
        self.chunks.iter().map(Chunk::heap_bytes).sum()
    }
}

pub enum Event {
    /// A new result begins. Later `Rows` belong to it.
    Columns(Vec<String>),
    Rows(Chunk),
    /// `rows`: rows returned, or for a statement with no result columns
    /// (INSERT, UPDATE, DDL…) the rows it affected.
    Done { rows: u64, elapsed: Duration },
    /// `at`: byte offset in the SQL the error points at, when the database says.
    Error { message: String, at: Option<usize> },
    /// Stopped by `Query::cancel`. Rows sent before it are kept.
    Canceled,
}

/// One tokio runtime for all database I/O. GPUI runs its own executor, so
/// tokio lives on its own threads and results cross over through channels.
static RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("yadbc-db")
        .enable_all()
        .build()
        .expect("tokio runtime")
});

/// A running query: its events, and the means to stop it.
pub struct Query {
    pub events: Receiver<Event>,
    stop: Arc<AtomicBool>,
    interrupt: Interrupt,
}

enum Interrupt {
    None,
    Pg(tokio_postgres::CancelToken, Tls),
    Sqlite(rusqlite::InterruptHandle),
}

impl Query {
    /// Stops the query: on the server too, not just the stream we read.
    pub fn cancel(&self) {
        // Producer gone: the query already finished. Sending a Postgres cancel
        // now could hit the next query on the same connection.
        if self.events.sender_count() == 0 {
            return;
        }
        self.stop.store(true, Ordering::Relaxed);
        match &self.interrupt {
            Interrupt::None => {}
            Interrupt::Pg(token, tls) => {
                let (token, tls) = (token.clone(), tls.clone());
                RT.spawn(async move {
                    let _ = token.cancel_query(tls).await;
                });
            }
            Interrupt::Sqlite(handle) => handle.interrupt(),
        }
    }
}

/// Batches rows into chunks and ships them to the UI.
struct Sink {
    tx: Sender<Event>,
    stop: Arc<AtomicBool>,
    chunk: Chunk,
    last_flush: Instant,
    started: Instant,
}

impl Sink {
    fn new() -> (Self, Receiver<Event>, Arc<AtomicBool>) {
        // Bounded so a fast producer can't outrun the UI by more than a few chunks.
        let (tx, rx) = async_channel::bounded(8);
        let stop = Arc::new(AtomicBool::new(false));
        let now = Instant::now();
        let sink = Self { tx, stop: stop.clone(), chunk: Chunk::default(), last_flush: now, started: now };
        (sink, rx, stop)
    }

    /// Returns false once canceled or the receiver is gone, so the producer stops.
    fn columns(&mut self, cols: Vec<String>) -> bool {
        self.flush();
        self.chunk = Chunk::new(cols.len());
        self.tx.send_blocking(Event::Columns(cols)).is_ok() && !self.stopped()
    }

    /// Call after each full row.
    fn row_done(&mut self) -> bool {
        let n = self.chunk.rows();
        if n >= CHUNK_ROWS || self.last_flush.elapsed() >= FLUSH_EVERY {
            return self.flush() && !self.stopped();
        }
        true
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn flush(&mut self) -> bool {
        self.last_flush = Instant::now();
        if self.chunk.rows() == 0 {
            return true;
        }
        let cols = self.chunk.cols;
        let mut full = std::mem::replace(&mut self.chunk, Chunk::new(cols));
        // Next chunk is likely the same size: reserve once, and drop growth slack
        // from the full one (otherwise up to 2x memory).
        self.chunk.text.reserve(full.text.len());
        self.chunk.ends.reserve(full.ends.len());
        full.text.shrink_to_fit();
        full.ends.shrink_to_fit();
        self.tx.send_blocking(Event::Rows(full)).is_ok()
    }

    fn finish(mut self, result: Result<u64, String>, at: Option<usize>) {
        self.flush();
        let ev = match result {
            _ if self.stopped() => Event::Canceled,
            Ok(rows) => Event::Done { rows, elapsed: self.started.elapsed() },
            Err(message) => Event::Error { message, at },
        };
        let _ = self.tx.send_blocking(ev);
    }
}

/// Generated data, for measuring the grid without a database.
pub fn synthetic(rows: usize, cols: usize) -> Query {
    let (mut sink, events, stop) = Sink::new();
    thread::spawn(move || {
        if !sink.columns((0..cols).map(|c| format!("col_{c}")).collect()) {
            return sink.finish(Ok(0), None);
        }
        for r in 0..rows {
            for c in 0..cols {
                match c % 4 {
                    0 => sink.chunk.push_fmt(r),
                    1 => sink.chunk.push_fmt(format_args!("user_{r}@example.com")),
                    2 if r % 7 == 0 => sink.chunk.push(None),
                    2 => sink.chunk.push_fmt(r as f64 * 1.5),
                    _ => sink.chunk.push(Some("2026-12-17 11:20:00+00")),
                }
            }
            if !sink.row_done() {
                return sink.finish(Ok(r as u64 + 1), None);
            }
        }
        sink.finish(Ok(rows as u64), None);
    });
    Query { events, stop, interrupt: Interrupt::None }
}

/// Which server certificates a TLS connection accepts.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Mozilla's root CAs, checked like libpq's `verify-full`.
    #[default]
    System,
    /// Also trust the certificates in this PEM file: a private CA, or the
    /// server's own self-signed certificate.
    CaFile(String),
    /// Encrypt but accept any certificate. Open to man-in-the-middle attacks.
    Insecure,
}

type Tls = tokio_postgres_rustls::MakeRustlsConnect;

/// A client certificate for servers that ask for one (libpq's `sslcert`/`sslkey`): PEM files.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ClientCert {
    pub cert: String,
    pub key: String,
}

impl ClientCert {
    fn load(&self) -> Result<(Vec<rustls::pki_types::CertificateDer<'static>>, rustls::pki_types::PrivateKeyDer<'static>), String> {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let certs = CertificateDer::pem_file_iter(&self.cert)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("Client certificate {}: {e}", self.cert))?;
        if certs.is_empty() {
            return Err(format!("Client certificate {}: no certificate found", self.cert));
        }
        // PKCS#8, PKCS#1 or SEC1; an encrypted key isn't supported.
        let key = PrivateKeyDer::from_pem_file(&self.key).map_err(|e| format!("Client key {}: {e}", self.key))?;
        Ok((certs, key))
    }
}

fn tls(trust: &Trust, client: Option<&ClientCert>) -> Result<Tls, String> {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    static SYSTEM: LazyLock<Tls> = LazyLock::new(|| {
        let config = config_builder().expect("rustls config").with_root_certificates(system_roots());
        Tls::new(config.with_no_client_auth())
    });
    let with_client = |config: rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert>| match client {
        None => Ok(config.with_no_client_auth()),
        Some(client) => {
            let (certs, key) = client.load()?;
            config.with_client_auth_cert(certs, key).map_err(|e| format!("Client certificate: {e}"))
        }
    };
    let verifier = match trust {
        Trust::System if client.is_none() => return Ok(SYSTEM.clone()),
        Trust::System => return Ok(Tls::new(with_client(config_builder()?.with_root_certificates(system_roots()))?)),
        Trust::Insecure => CertVerifier { webpki: None, pinned: vec![], provider: provider() },
        Trust::CaFile(path) => {
            let read_err = |e: rustls::pki_types::pem::Error| format!("CA file {path}: {e}");
            let pinned = CertificateDer::pem_file_iter(path)
                .map_err(read_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(read_err)?;
            if pinned.is_empty() {
                return Err(format!("CA file {path}: no certificates found"));
            }
            let mut roots = system_roots();
            roots.add_parsable_certificates(pinned.iter().cloned());
            let webpki = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider())
                .build()
                .map_err(|e| e.to_string())?;
            CertVerifier { webpki: Some(webpki), pinned, provider: provider() }
        }
    };
    let config = config_builder()?.dangerous().with_custom_certificate_verifier(Arc::new(verifier));
    Ok(Tls::new(with_client(config)?))
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn config_builder() -> Result<rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>, String> {
    rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())
}

fn system_roots() -> rustls::RootCertStore {
    rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

/// Verifier for `Trust::CaFile` and `Trust::Insecure`.
///
/// A server presenting one of the `pinned` certificates is accepted as is:
/// that covers the common self-signed server cert, which is marked as a CA and
/// so is refused as a server cert by normal chain checks even when trusted.
/// Anything else goes through `webpki`; with no `webpki` (Insecure) every
/// certificate is accepted. Handshake signatures are always checked.
#[derive(Debug)]
struct CertVerifier {
    webpki: Option<Arc<rustls::client::WebPkiServerVerifier>>,
    pinned: Vec<rustls::pki_types::CertificateDer<'static>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for CertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if self.pinned.iter().any(|c| c.as_ref() == end_entity.as_ref()) {
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }
        match &self.webpki {
            Some(v) => v.verify_server_cert(end_entity, intermediates, server_name, ocsp, now),
            None => Ok(rustls::client::danger::ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// Server errors carry severity, message, detail and hint; the plain
/// `Display` of `tokio_postgres::Error` says only "db error".
/// Postgres reports a 1-based character position; turn it into a byte offset.
fn pg_position(e: &tokio_postgres::Error, sql: &str) -> Option<usize> {
    use tokio_postgres::error::ErrorPosition;
    let Some(ErrorPosition::Original(n)) = e.as_db_error()?.position() else { return None };
    let n = (*n as usize).checked_sub(1)?;
    sql.char_indices().map(|(i, _)| i).chain([sql.len()]).nth(n)
}

fn pg_err(e: tokio_postgres::Error) -> String {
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
}

impl Pg {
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

    /// Another connection to the same server, as the same user.
    pub async fn reconnect(&self) -> Result<Pg, String> {
        let config = match &self.password_command {
            None => self.config.clone(),
            Some(command) => {
                let command = command.clone();
                let password = RT.spawn_blocking(move || auth::run_password_command(&command)).await.map_err(|e| e.to_string())??;
                let mut config = (*self.config).clone();
                config.password(password);
                Arc::new(config)
            }
        };
        let mut pg = Self::connect_with(config, self.tls.clone()).await?;
        pg.tunnel = self.tunnel.clone();
        pg.password_command = self.password_command.clone();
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
            Ok(Pg { client: Arc::new(client), tls, config, tunnel: None, password_command: None })
        });
        task.await.map_err(|e| e.to_string())?
    }

    /// Connects with a `postgres://` URL and the system's trusted CAs.
    pub async fn connect_url(url: &str) -> Result<Pg, String> {
        let config = url.parse().map_err(pg_err)?;
        Self::connect(config, &Trust::System).await
    }

    /// Streams `sql` over the simple (text) protocol: cells arrive as text,
    /// ready to display, with no per-type decoding.
    pub fn query(&self, sql: String) -> Query {
        self.run(sql, false)
    }

    /// Like [`Pg::query`], for one statement that can't change anything: it runs
    /// in a read-only transaction that is always rolled back. More than one
    /// statement is refused, so none of them can end that transaction early.
    // ponytail: a function that opens its own connection (dblink) still writes;
    // a read-only database role is the real guarantee.
    pub fn query_read_only(&self, sql: String) -> Query {
        self.run(sql, true)
    }

    pub fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    fn run(&self, sql: String, read_only: bool) -> Query {
        let (mut sink, events, stop) = Sink::new();
        let client = self.client.clone();
        // The stream is driven by RT; this thread only blocks on the bounded
        // channel when the UI falls behind, which a runtime worker must not do.
        thread::spawn(move || {
            let result = RT.block_on(async {
                use futures_util::StreamExt;
                use tokio_postgres::SimpleQueryMessage::*;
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

/// Opens an existing SQLite file; never creates one.
/// Read-only also covers databases it attaches.
fn sqlite_open(path: &str, read_only: bool) -> rusqlite::Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let mode = if read_only { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
    rusqlite::Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX)
}

/// Runs `sql` against the SQLite file at `path`, which must already exist.
// ponytail: opens a connection per query; keep one per saved connection once
// those exist.
pub fn sqlite(path: String, sql: String) -> Query {
    sqlite_query(path, sql, false)
}

fn sqlite_query(path: String, sql: String, read_only: bool) -> Query {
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
            let mut batch = rusqlite::Batch::new(&conn, &sql);
            let (mut last, mut any_columns) = (0u64, false);
            while let Some(mut stmt) = batch.next()? {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(q: &Query) -> Result<ResultSet, String> {
        let mut rs = ResultSet::default();
        while let Ok(ev) = q.events.recv_blocking() {
            match ev {
                Event::Columns(c) => rs = ResultSet::new(c),
                Event::Rows(chunk) => rs.append(chunk),
                Event::Done { .. } => return Ok(rs),
                Event::Error { message, .. } => return Err(message),
                Event::Canceled => return Err("canceled".into()),
            }
        }
        Err("channel closed without Done".into())
    }

    /// Cancels `q` after `after`, and returns its error and how long it took to stop.
    fn cancel_after(q: Query, after: Duration) -> (String, Duration) {
        thread::sleep(after);
        let t = Instant::now();
        q.cancel();
        let err = collect(&q).err().expect("canceled query should end in an error");
        (err, t.elapsed())
    }

    /// The `rows` of the final `Done` event.
    fn done_rows(q: &Query) -> u64 {
        while let Ok(ev) = q.events.recv_blocking() {
            match ev {
                Event::Done { rows, .. } => return rows,
                Event::Error { message, .. } => panic!("{message}"),
                _ => {}
            }
        }
        panic!("no Done event")
    }

    #[test]
    fn sqlite_reports_affected_rows() {
        let path = std::env::temp_dir().join(format!("yadbc-affected-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
        let run = |sql: &str| done_rows(&sqlite(path.to_string_lossy().into(), sql.into()));
        assert_eq!(run("insert into t values (1), (2), (3)"), 3);
        assert_eq!(run("update t set x = x + 1 where x > 1"), 2);
        assert_eq!(run("select * from t"), 3);
        std::fs::remove_file(&path).unwrap();
    }

    /// Every result set of a run, in order, and the error if it ended in one.
    fn all_results(q: &Query) -> (Vec<ResultSet>, Option<(String, Option<usize>)>) {
        let mut out: Vec<ResultSet> = vec![];
        while let Ok(ev) = q.events.recv_blocking() {
            match ev {
                Event::Columns(c) => out.push(ResultSet::new(c)),
                Event::Rows(chunk) => out.last_mut().unwrap().append(chunk),
                Event::Error { message, at } => return (out, Some((message, at))),
                _ => {}
            }
        }
        (out, None)
    }

    #[test]
    fn sqlite_runs_every_statement() {
        let path = std::env::temp_dir().join(format!("yadbc-multi-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
        let run = |sql: &str| all_results(&sqlite(path.to_string_lossy().into(), sql.into()));
        let (results, error) = run("insert into t values (1), (2); select x from t; select 'two' as y;");
        assert_eq!(error, None);
        assert_eq!(results.iter().map(|r| (r.columns.clone(), r.rows())).collect::<Vec<_>>(), [(vec!["x".to_string()], 2), (vec!["y".to_string()], 1)]);
        let sql = "select 1;\nselect * frm t";
        let (results, error) = run(sql);
        assert_eq!(results.len(), 1);
        let (_, at) = error.expect("syntax error");
        assert_eq!(&sql[at.unwrap()..], "frm t", "points into the second statement");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn chunk_roundtrip() {
        let mut c = Chunk::new(2);
        for v in [Some("a"), None, Some(""), Some("dé")] {
            c.push(v);
        }
        assert_eq!(c.rows(), 2);
        assert_eq!([c.get(0, 0), c.get(0, 1), c.get(1, 0), c.get(1, 1)], [Some("a"), None, Some(""), Some("dé")]);
    }

    #[test]
    fn synthetic_spans_chunks() {
        let rs = collect(&synthetic(10_000, 4)).unwrap();
        assert_eq!(rs.rows(), 10_000);
        assert_eq!(rs.get(9_999, 0), Some("9999"));
        assert_eq!(rs.get(7_000, 2), None); // 7000 % 7 == 0
    }

    #[test]
    fn synthetic_cancel() {
        let (err, took) = cancel_after(synthetic(100_000_000, 4), Duration::from_millis(50));
        assert_eq!(err, "canceled");
        assert!(took < Duration::from_millis(200), "{took:?}");
    }

    #[test]
    fn sqlite_types() {
        let sql = "select 1 as i, 2.5 as f, 'x' as t, null as n, x'0102' as b union all select 2, 0, '', null, null";
        let rs = collect(&sqlite(":memory:".into(), sql.into())).unwrap();
        assert_eq!(rs.columns, ["i", "f", "t", "n", "b"]);
        assert_eq!((0..5).map(|c| rs.get(0, c)).collect::<Vec<_>>(), [Some("1"), Some("2.5"), Some("x"), None, Some("<blob 2 bytes>")]);
        assert_eq!(rs.get(1, 2), Some(""));
    }

    #[test]
    fn sqlite_missing_file_is_an_error_not_a_new_db() {
        let path = std::env::temp_dir().join("yadbc-does-not-exist.db");
        assert!(collect(&sqlite(path.to_string_lossy().into(), "select 1".into())).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn sqlite_interrupt_stops_a_query_with_no_rows_yet() {
        // Counts forever and yields no row until done: only interrupt() can stop it.
        let sql = "with recursive c(x) as (select 1 union all select x + 1 from c) select count(*) from c";
        let (err, took) = cancel_after(sqlite(":memory:".into(), sql.into()), Duration::from_millis(100));
        assert_eq!(err, "canceled");
        assert!(took < Duration::from_millis(200), "{took:?}");
    }

    /// The byte offset an error points at, if any.
    fn error_at(q: &Query) -> Option<usize> {
        while let Ok(ev) = q.events.recv_blocking() {
            if let Event::Error { at, .. } = ev {
                return at;
            }
        }
        panic!("no error")
    }

    #[test]
    fn errors_point_into_the_sql() {
        let sql = "select 'é', nope from (select 1) t";
        assert_eq!(error_at(&sqlite(":memory:".into(), sql.into())), sql.find("nope"));
        if let Some(pg) = pg() {
            assert_eq!(error_at(&pg.query(sql.into())), sql.find("nope"));
        }
    }

    /// Set YADBC_TEST_PG=postgres://... to run the Postgres tests.
    fn pg() -> Option<Pg> {
        let url = std::env::var("YADBC_TEST_PG").ok()?;
        Some(RT.block_on(Pg::connect_url(&url)).expect("connect"))
    }

    #[test]
    fn pg_read_only_query_cannot_write() {
        let Some(pg) = pg() else { return };
        let table = format!("yadbc_ro_{}", std::process::id());
        collect(&pg.query(format!("create table {table} (x int)"))).unwrap();
        let ro = |sql: String| collect(&pg.query_read_only(sql));
        assert_eq!(ro(format!("select count(*) from {table}")).unwrap().get(0, 0), Some("0"));
        for sql in [
            format!("insert into {table} values (1)"),
            format!("commit; insert into {table} values (1)"),
            format!("set transaction read write; insert into {table} values (1)"),
            "set transaction read write".into(),
        ] {
            assert!(ro(sql.clone()).is_err(), "{sql} should be refused");
        }
        // A SET is rolled back with the rest, and the connection still works for writes.
        ro("set default_transaction_read_only = off".into()).unwrap();
        collect(&pg.query(format!("insert into {table} values (1)"))).unwrap();
        assert_eq!(ro(format!("select count(*) from {table}")).unwrap().get(0, 0), Some("1"));
        collect(&pg.query(format!("drop table {table}"))).unwrap();
    }

    #[test]
    fn sqlite_read_only_query_cannot_write() {
        let path = std::env::temp_dir().join(format!("yadbc-ro-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x)").unwrap();
        let ro = |sql: &str| collect(&sqlite_query(path.to_string_lossy().into(), sql.into(), true));
        assert!(ro("insert into t values (1)").is_err());
        assert!(ro("pragma query_only = off; insert into t values (1)").is_err());
        assert_eq!(ro("select count(*) from t").unwrap().get(0, 0), Some("0"));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pg_reconnect_opens_an_independent_connection() {
        let Some(pg) = pg() else { return };
        let other = RT.block_on(pg.reconnect()).unwrap();
        // The original is busy; the new connection answers anyway.
        let slow = pg.query("select pg_sleep(1)".into());
        let started = Instant::now();
        let pid = |p: &Pg| collect(&p.query("select pg_backend_pid()".into())).unwrap().get(0, 0).unwrap().to_string();
        let other_pid = pid(&other);
        assert!(started.elapsed() < Duration::from_millis(500));
        collect(&slow).unwrap();
        assert_ne!(pid(&pg), other_pid);
    }

    #[test]
    fn pg_streams_and_reuses_connection() {
        let Some(pg) = pg() else { return };
        let rs = collect(&pg.query("select g, null::text from generate_series(1, 10000) g".into())).unwrap();
        assert_eq!((rs.rows(), rs.get(9_999, 0), rs.get(0, 1)), (10_000, Some("10000"), None));
        let err = collect(&pg.query("select nope".into())).err().unwrap();
        assert!(err.contains("nope"), "{err}");
        assert_eq!(collect(&pg.query("select 1".into())).unwrap().get(0, 0), Some("1"));
        assert_eq!(done_rows(&pg.query("create temp table t as select generate_series(1, 5) x".into())), 5);
        assert_eq!(done_rows(&pg.query("update t set x = 0 where x > 2".into())), 3);
        assert_eq!(done_rows(&pg.query("select * from t".into())), 5);
    }

    /// YADBC_TEST_PG_SELF_SIGNED=postgres://... pointing at a server with a self-signed cert.
    #[test]
    fn pg_tls_rejects_untrusted_cert() {
        let Ok(url) = std::env::var("YADBC_TEST_PG_SELF_SIGNED") else { return };
        let err = RT.block_on(Pg::connect_url(&url)).err().expect("self-signed cert must be rejected");
        assert!(err.to_lowercase().contains("certificate"), "{err}");
    }

    #[test]
    fn pg_cancel_stops_the_server() {
        let Some(pg) = pg() else { return };
        let (err, took) = cancel_after(pg.query("select pg_sleep(30)".into()), Duration::from_millis(200));
        assert_eq!(err, "canceled");
        assert!(took < Duration::from_millis(500), "{took:?}");
        // The connection is still usable afterwards.
        assert_eq!(collect(&pg.query("select 1".into())).unwrap().get(0, 0), Some("1"));
    }
}
