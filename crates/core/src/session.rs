//! An open connection: connecting from saved settings, running queries, and
//! everything that differs between the drivers.

use crate::connections::{Connection, Kind};
use crate::{Pg, Query};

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
            Kind::Postgres(settings) => Ok(Session::Pg(Pg::open(settings, password, ssh_secret).await?)),
            Kind::Sqlite { path } => {
                crate::sqlite::check_database(path).await?;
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

    /// Runs `sql` without letting it change the database. Postgres takes one
    /// statement; see [`Pg::query_read_only`].
    pub fn query_read_only(&self, sql: String) -> Query {
        match self {
            Session::Pg(pg) => pg.query_read_only(sql),
            Session::Sqlite(path) => crate::sqlite::sqlite_query(path.clone(), sql, true),
            Session::Synthetic { .. } => self.query(sql),
        }
    }

    /// Whether the server closed the connection, so queries need a new session.
    pub fn is_closed(&self) -> bool {
        matches!(self, Session::Pg(pg) if pg.is_closed())
    }

    /// Runs `statements` in one transaction: all of them, or none if one fails.
    pub async fn apply(&self, statements: Vec<String>) -> Result<(), String> {
        let sql = statements.join(";\n");
        match self {
            Session::Pg(pg) => pg.execute_atomically(sql).await,
            Session::Sqlite(path) => crate::sqlite::execute_atomically(path.clone(), sql).await,
            Session::Synthetic { .. } => Err("Generated rows can't be edited.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::{PgSettings, SslMode};
    use crate::{ClientCert, Trust};
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yadbc-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("connections.toml")
    }

    #[test]
    fn sqlite_open_rejects_missing_and_non_db_files() {
        let missing = Connection::new("x".into(), Kind::Sqlite { path: "/nonexistent/x.db".into() });
        assert!(crate::query::RT.block_on(Session::open(&missing, None, None)).is_err());
        let path = tmp("notdb");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not a database at all, just some text that is long enough").unwrap();
        let not_db = Connection::new("x".into(), Kind::Sqlite { path: path.to_string_lossy().into() });
        assert!(crate::query::RT.block_on(Session::open(&not_db, None, None)).is_err());
    }

    /// YADBC_TEST_PG_MTLS=dir: a server on 127.0.0.1:55434 that wants a client certificate
    /// for `certuser` (dir has ca.pem, client.pem/.key, rogue.pem/.key from another CA),
    /// and takes postgres/test by password.
    #[test]
    fn pg_client_certificate_and_password_command() {
        let Ok(dir) = std::env::var("YADBC_TEST_PG_MTLS") else { return };
        let conn = |user: &str, cert: Option<(&str, &str)>, command: Option<&str>| {
            let settings = PgSettings {
                host: "127.0.0.1".into(),
                port: 55434,
                user: user.into(),
                database: "postgres".into(),
                ssl_mode: SslMode::Require,
                trust: Trust::CaFile(format!("{dir}/ca.pem")),
                client_cert: cert.map(|(c, k)| ClientCert { cert: format!("{dir}/{c}"), key: format!("{dir}/{k}") }),
                password_command: command.map(str::to_string),
                ..PgSettings::default()
            };
            let conn = Connection::new("t".into(), Kind::Postgres(settings));
            crate::query::RT.block_on(Session::open(&conn, None, None)).map(|session| {
                let Session::Pg(pg) = session else { unreachable!() };
                pg
            })
        };
        let pg = conn("certuser", Some(("client.pem", "client.key")), None).expect("client certificate accepted");
        assert_eq!(crate::ssh::tests::one_value(&pg, "select current_user").unwrap(), "certuser");
        assert!(conn("certuser", None, None).is_err(), "no certificate");
        assert!(conn("certuser", Some(("rogue.pem", "rogue.key")), None).is_err(), "certificate from another CA");
        assert!(conn("certuser", Some(("client.pem", "missing.key")), None).err().unwrap().contains("Client key"));

        // The command runs at connect, and again for each new tab's connection.
        let count = std::env::temp_dir().join(format!("yadbc-pwcmd-{}", std::process::id()));
        let command = format!("echo x >> {}; echo test", count.display());
        let pg = conn("postgres", None, Some(&command)).expect("password from the command");
        crate::query::RT.block_on(pg.reconnect()).expect("reconnect runs it again");
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 2);
        let _ = std::fs::remove_file(&count);
        assert!(conn("postgres", None, Some("exit 1")).err().unwrap().contains("Password command failed"));
    }

    /// YADBC_TEST_PG_SELF_SIGNED=postgres://... (server with a self-signed cert)
    /// and YADBC_TEST_PG_CA=path/to/that/cert.pem.
    #[test]
    fn pg_trust_options() {
        let (Ok(url), Ok(ca)) = (std::env::var("YADBC_TEST_PG_SELF_SIGNED"), std::env::var("YADBC_TEST_PG_CA")) else {
            return;
        };
        let config: tokio_postgres::Config = url.parse().unwrap();
        let connect = |trust: Trust| crate::query::RT.block_on(Pg::connect(config.clone(), &trust)).map(|_| ());
        assert!(connect(Trust::System).is_err());
        connect(Trust::CaFile(ca)).expect("pinned self-signed cert");
        connect(Trust::Insecure).expect("insecure accepts anything");
        assert!(connect(Trust::CaFile("/nonexistent.pem".into())).unwrap_err().contains("CA file"));
    }
}
