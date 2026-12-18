//! Saved connections: settings in a TOML file, passwords in the OS keyring.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ssh::SshSettings;
use crate::{ClientCert, Trust};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// Stable key for the keyring entry; never shown.
    pub id: String,
    pub name: String,
    /// Tells this connection apart, such as red for production: one of [`COLORS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Refuse writes: every transaction is read-only, and tables can't be edited.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    #[serde(flatten)]
    pub kind: Kind,
}

/// The colours a connection can be tagged with.
pub const COLORS: [&str; 6] = ["red", "yellow", "green", "cyan", "blue", "magenta"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "driver", rename_all = "lowercase")]
#[allow(clippy::large_enum_variant, reason = "a few per app, read from a file")]
pub enum Kind {
    Postgres(ServerSettings),
    Mysql(ServerSettings),
    Sqlite { path: String },
}

impl Kind {
    /// How to reach the database server; None for a database file.
    pub fn server(&self) -> Option<&ServerSettings> {
        match self {
            Kind::Postgres(s) | Kind::Mysql(s) => Some(s),
            Kind::Sqlite { .. } => None,
        }
    }

    /// The database's product name, as people know it.
    pub fn label(&self) -> &'static str {
        match self {
            Kind::Postgres(_) => "PostgreSQL",
            Kind::Mysql(_) => "MySQL",
            Kind::Sqlite { .. } => "SQLite",
        }
    }
}

/// A database server's address, login and how to reach it: TLS, an SSH tunnel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerSettings {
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
    /// Presented when the server asks for a client certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<ClientCert>,
    /// Prints the password, run at each connect: cloud IAM tokens, password managers.
    /// Unset: the keyring's password, else `~/.pgpass`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_command: Option<String>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            host: "localhost".into(),
            port: 5432,
            user: "postgres".into(),
            database: String::new(),
            ssl_mode: SslMode::default(),
            trust: Trust::default(),
            ssh: None,
            client_cert: None,
            password_command: None,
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
        Self { id: format!("{nanos:x}"), name, color: None, read_only: false, kind }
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
    if password.is_empty() {
        return forget_password(id);
    }
    keyring_result(keyring_entry(id)?.set_password(password))
}

/// Removes the password saved under `id`, if there is one.
pub fn forget_password(id: &str) -> Result<(), String> {
    keyring_result(keyring_entry(id)?.delete_credential())
}

fn keyring_entry(id: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, id).map_err(|e| format!("keyring: {e}"))
}

fn keyring_result(result: keyring::Result<()>) -> Result<(), String> {
    match result {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("keyring: {e}")),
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
            Connection::new("local".into(), Kind::Postgres(ServerSettings::default())),
            Connection::new(
                "staging".into(),
                Kind::Postgres(ServerSettings {
                    ssl_mode: SslMode::Require,
                    trust: Trust::CaFile("/etc/ca.pem".into()),
                    ..Default::default()
                }),
            ),
            Connection::new("insecure".into(), Kind::Postgres(ServerSettings { trust: Trust::Insecure, ..Default::default() })),
            Connection::new("file".into(), Kind::Sqlite { path: "/tmp/x.db".into() }),
        ];
        save(&path, &list).unwrap();
        assert_eq!(load(&path).unwrap(), list);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("driver = \"postgres\"") && !text.contains("password"), "{text}");
    }
}
