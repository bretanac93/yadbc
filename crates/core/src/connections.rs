//! Saved connections: settings in a TOML file, passwords in the OS keyring.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ssh::{self, SshSettings};
use crate::{Event, Pg, Query, Trust};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// Stable key for the keyring entry; never shown.
    pub id: String,
    pub name: String,
    #[serde(flatten)]
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "lowercase")]
pub enum Kind {
    Postgres(PgSettings),
    Sqlite { path: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PgSettings {
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub ssl_mode: SslMode,
    #[serde(default)]
    pub trust: Trust,
    /// Reach the server through an SSH tunnel; `host` is then as seen from the SSH server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshSettings>,
}

impl Default for PgSettings {
    fn default() -> Self {
        Self {
            host: "localhost".into(),
            port: 5432,
            user: "postgres".into(),
            database: String::new(),
            ssl_mode: SslMode::default(),
            trust: Trust::default(),
            ssh: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SslMode {
    Disable,
    /// TLS if the server offers it.
    #[default]
    Prefer,
    Require,
}

impl Connection {
    pub fn new(name: String, kind: Kind) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self { id: format!("{nanos:x}"), name, kind }
    }
}

/// `~/.config/yadbc/connections.toml` on Linux; the platform's config dir elsewhere.
pub fn default_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("connections.toml")
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default, rename = "connection")]
    connections: Vec<Connection>,
}

pub fn load(path: &Path) -> Result<Vec<Connection>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str::<File>(&text)
            .map(|f| f.connections)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Writes to a temporary file and renames it over the old one, so a crash
/// mid-write never leaves a truncated file behind.
pub fn save(path: &Path, connections: &[Connection]) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let text = toml::to_string(&File { connections: connections.to_vec() }).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(err)?;
    std::fs::rename(&tmp, path).map_err(err)
}

const KEYRING_SERVICE: &str = "yadbc";

/// The keyring entry for a connection's SSH passphrase or password.
pub fn ssh_secret_id(id: &str) -> String {
    format!("{id}.ssh")
}

/// Blocking (talks to the keyring daemon): call off the UI thread.
pub fn password(id: &str) -> Result<Option<String>, String> {
    match keyring::Entry::new(KEYRING_SERVICE, id).and_then(|e| e.get_password()) {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("keyring: {e}")),
    }
}

/// Stores `password`, or removes the entry when it's empty. Blocking.
pub fn set_password(id: &str, password: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, id).map_err(|e| format!("keyring: {e}"))?;
    let result = if password.is_empty() { entry.delete_credential() } else { entry.set_password(password) };
    match result {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("keyring: {e}")),
    }
}

/// An open connection that queries can run on.
#[derive(Clone)]
pub enum Session {
    Pg(Pg),
    Sqlite(String),
    /// Generated rows for benchmarks; ignores the SQL.
    Synthetic { rows: usize, cols: usize },
}

impl Session {
    /// A separate session to the same database, so its queries and cancels don't
    /// interfere with this one's. A Postgres connection runs one query at a time.
    pub async fn fork(&self) -> Result<Session, String> {
        Ok(match self {
            Session::Pg(pg) => Session::Pg(pg.reconnect().await?),
            other => other.clone(),
        })
    }

    /// Connects, or for SQLite checks that the file is a database. Awaitable
    /// from any executor.
    /// `ssh_secret` is the SSH key's passphrase or the SSH password, when there's a tunnel.
    pub async fn open(conn: &Connection, password: Option<String>, ssh_secret: Option<String>) -> Result<Session, String> {
        match &conn.kind {
            Kind::Postgres(s) => {
                let mut config = tokio_postgres::Config::new();
                config.host(&s.host).user(&s.user).ssl_mode(match s.ssl_mode {
                    SslMode::Disable => tokio_postgres::config::SslMode::Disable,
                    SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
                    SslMode::Require => tokio_postgres::config::SslMode::Require,
                });
                if !s.database.is_empty() {
                    config.dbname(&s.database);
                }
                if let Some(pw) = password {
                    config.password(pw);
                }
                Ok(Session::Pg(match &s.ssh {
                    Some(tunnel) => {
                        let tunnel = ssh::open(tunnel, ssh_secret, s.host.clone(), s.port).await?;
                        Pg::connect_via(config, &s.trust, tunnel).await?
                    }
                    None => Pg::connect(config.port(s.port).clone(), &s.trust).await?,
                }))
            }
            Kind::Sqlite { path } => {
                let query = crate::sqlite(path.clone(), "select count(*) from sqlite_master".into());
                while let Ok(ev) = query.events.recv().await {
                    if let Event::Error { message: e, .. } = ev {
                        return Err(e);
                    }
                }
                Ok(Session::Sqlite(path.clone()))
            }
        }
    }

    pub fn query(&self, sql: String) -> Query {
        match self {
            Session::Pg(pg) => pg.query(sql),
            Session::Sqlite(path) => crate::sqlite(path.clone(), sql),
            Session::Synthetic { rows, cols } => crate::synthetic(*rows, *cols),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yadbc-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("connections.toml")
    }

    #[test]
    fn save_and_load_roundtrip() {
        let path = tmp("roundtrip");
        assert_eq!(load(&path).unwrap(), vec![]); // missing file is an empty list
        let list = vec![
            Connection::new("local".into(), Kind::Postgres(PgSettings::default())),
            Connection::new(
                "staging".into(),
                Kind::Postgres(PgSettings {
                    ssl_mode: SslMode::Require,
                    trust: Trust::CaFile("/etc/ca.pem".into()),
                    ..Default::default()
                }),
            ),
            Connection::new("insecure".into(), Kind::Postgres(PgSettings { trust: Trust::Insecure, ..Default::default() })),
            Connection::new("file".into(), Kind::Sqlite { path: "/tmp/x.db".into() }),
        ];
        save(&path, &list).unwrap();
        assert_eq!(load(&path).unwrap(), list);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("driver = \"postgres\"") && !text.contains("password"), "{text}");
    }

    #[test]
    fn sqlite_open_rejects_missing_and_non_db_files() {
        let missing = Connection::new("x".into(), Kind::Sqlite { path: "/nonexistent/x.db".into() });
        assert!(crate::RT.block_on(Session::open(&missing, None, None)).is_err());
        let path = tmp("notdb");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not a database at all, just some text that is long enough").unwrap();
        let not_db = Connection::new("x".into(), Kind::Sqlite { path: path.to_string_lossy().into() });
        assert!(crate::RT.block_on(Session::open(&not_db, None, None)).is_err());
    }

    /// YADBC_TEST_PG_SELF_SIGNED=postgres://... (server with a self-signed cert)
    /// and YADBC_TEST_PG_CA=path/to/that/cert.pem.
    #[test]
    fn pg_trust_options() {
        let (Ok(url), Ok(ca)) = (std::env::var("YADBC_TEST_PG_SELF_SIGNED"), std::env::var("YADBC_TEST_PG_CA")) else {
            return;
        };
        let config: tokio_postgres::Config = url.parse().unwrap();
        let connect = |trust: Trust| crate::RT.block_on(Pg::connect(config.clone(), &trust)).map(|_| ());
        assert!(connect(Trust::System).is_err());
        connect(Trust::CaFile(ca)).expect("pinned self-signed cert");
        connect(Trust::Insecure).expect("insecure accepts anything");
        assert!(connect(Trust::CaFile("/nonexistent.pem".into())).unwrap_err().contains("CA file"));
    }
}
