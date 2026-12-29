//! An open connection: connecting from saved settings, running queries, and
//! everything that differs between the drivers.

use std::time::Duration;

use crate::connections::{Connection, Kind};
use crate::drivers::mysql::Mysql;
use crate::drivers::sqlite::Sqlite;
use crate::transaction::{self, Transaction, TxCommand, TxState};
use crate::{Pg, Query};

/// An open connection that queries can run on.
#[derive(Clone)]
pub enum Session {
    Pg(Pg),
    Mysql(Mysql),
    Sqlite(Sqlite),
    /// Generated rows for benchmarks; ignores the SQL.
    Synthetic { rows: usize, cols: usize },
}

impl Session {
    /// A separate session to the same database, so its queries and cancels don't
    /// interfere with this one's. A Postgres connection runs one query at a time.
    pub async fn fork(&self) -> Result<Session, String> {
        Ok(match self {
            Session::Pg(pg) => Session::Pg(pg.reconnect().await?),
            Session::Mysql(my) => Session::Mysql(my.reconnect().await?),
            Session::Sqlite(lite) => Session::Sqlite(lite.reconnect()),
            Session::Synthetic { .. } => self.clone(),
        })
    }

    /// Runs, saves, imports and plans on this session, and on ones forked from
    /// it, are stopped once they have waited this long for the database. Clones
    /// made before keep their own limit.
    pub fn with_timeout(mut self, limit: Option<Duration>) -> Session {
        match &mut self {
            Session::Pg(pg) => pg.limit = limit,
            Session::Mysql(my) => my.limit = limit,
            Session::Sqlite(lite) => lite.limit = limit,
            Session::Synthetic { .. } => {}
        }
        self
    }

    /// For Postgres: the database connected to, and the others on the server
    /// that can be connected to. None for SQLite, whose file is the database, and
    /// MySQL, whose databases are listed as schemas.
    pub async fn databases(&self) -> Option<Result<(String, Vec<String>), String>> {
        let Session::Pg(pg) = self else { return None };
        Some(pg.databases().await.map(|names| (pg.database(), names)))
    }

    /// The Postgres database connected to; None for other drivers.
    pub fn database(&self) -> Option<String> {
        match self {
            Session::Pg(pg) => Some(pg.database()),
            _ => None,
        }
    }

    /// The database a statement without a schema reaches now, to show before
    /// running one: SQLite's file name, and for MySQL the last `use`, if any.
    ///
    /// # Errors
    /// When MySQL doesn't answer.
    pub async fn current_database(&self) -> Result<Option<String>, String> {
        Ok(match self {
            Session::Pg(pg) => Some(pg.database()),
            Session::Mysql(my) => crate::schema::collect(my.query("select database()".into())).await?.get(0, 0).map(String::from),
            Session::Sqlite(lite) => std::path::Path::new(&lite.path).file_name().map(|n| n.to_string_lossy().into_owned()),
            Session::Synthetic { .. } => None,
        })
    }

    /// The same connection to another database on the server.
    pub async fn with_database(&self, database: &str) -> Result<Session, String> {
        match self {
            Session::Pg(pg) => Ok(Session::Pg(pg.reconnect_to(Some(database)).await?)),
            _ => Err("Only Postgres has other databases.".into()),
        }
    }

    /// Connects, or for SQLite checks that the file is a database. Awaitable
    /// from any executor.
    /// `ssh_secret` is the SSH key's passphrase or the SSH password, when there's a tunnel.
    pub async fn open(conn: &Connection, password: Option<String>, ssh_secret: Option<String>) -> Result<Session, String> {
        if conn.needs_login {
            return Err(format!("“{}” was imported without its password. Open it in yadbc and enter it first.", conn.name));
        }
        match &conn.kind {
            Kind::Postgres(settings) => Ok(Session::Pg(Pg::open(settings, password, ssh_secret, conn.read_only).await?.with_masks(&conn.masks).await)),
            Kind::Mysql(settings) => Ok(Session::Mysql(Mysql::open(settings, password, ssh_secret, conn.read_only).await?.with_masks(&conn.masks).await)),
            Kind::Sqlite { path } => Ok(Session::Sqlite(Sqlite::open(path, conn.read_only).await?.with_masks(&conn.masks))),
        }
    }

    pub fn query(&self, sql: String) -> Query {
        if let Err(e) = self.check_placeholder(&sql) {
            return Query::refused(e);
        }
        match self {
            Session::Pg(pg) => pg.query(sql),
            Session::Mysql(my) => my.query(sql),
            Session::Sqlite(lite) => lite.query(sql),
            Session::Synthetic { rows, cols } => crate::synthetic(*rows, *cols),
        }
    }

    /// Runs `sql` without letting it change the database. Postgres takes one
    /// statement; see [`Pg::query_read_only`].
    pub fn query_read_only(&self, sql: String) -> Query {
        if let Err(e) = self.check_placeholder(&sql) {
            return Query::refused(e);
        }
        match self {
            Session::Pg(pg) => pg.query_read_only(sql),
            Session::Mysql(my) => my.query_read_only(sql),
            Session::Sqlite(lite) => lite.query_read_only(sql),
            Session::Synthetic { .. } => self.query(sql),
        }
    }

    /// Whether some columns' values are hidden.
    pub fn has_masks(&self) -> bool {
        match self {
            Session::Pg(pg) => pg.has_masks(),
            Session::Mysql(my) => my.has_masks(),
            Session::Sqlite(lite) => lite.has_masks(),
            Session::Synthetic { .. } => false,
        }
    }

    /// Where columns are masked, SQL holding the placeholder is refused, however
    /// it got there: running it could write it over the real value.
    fn check_placeholder(&self, sql: &str) -> Result<(), String> {
        if self.has_masks() { crate::mask::refuse_placeholder(sql) } else { Ok(()) }
    }

    /// Something to cancel one operation with, such as
    /// [`explain`](crate::explain::explain).
    pub fn stopper(&self) -> crate::Stopper {
        crate::Stopper::new(match self {
            Session::Pg(pg) => pg.interrupt(),
            Session::Mysql(my) => my.interrupt(),
            // Its plans don't run anything.
            Session::Sqlite(_) | Session::Synthetic { .. } => std::sync::Arc::new(crate::query::Interrupt::None),
        })
    }

    /// How this database spells the SQL yadbc writes.
    pub fn dialect(&self) -> crate::Dialect {
        match self {
            Session::Pg(_) | Session::Synthetic { .. } => crate::Dialect::POSTGRES,
            Session::Mysql(_) => crate::Dialect::MYSQL,
            Session::Sqlite(_) => crate::Dialect::SQLITE,
        }
    }

    /// Whether the server closed the connection, so queries need a new session.
    pub fn is_closed(&self) -> bool {
        match self {
            Session::Pg(pg) => pg.is_closed(),
            Session::Mysql(my) => my.is_closed(),
            _ => false,
        }
    }

    /// Whether writes are refused, as the connection's settings asked.
    pub fn is_read_only(&self) -> bool {
        match self {
            Session::Pg(pg) => pg.is_read_only(),
            Session::Mysql(my) => my.is_read_only(),
            Session::Sqlite(lite) => lite.read_only,
            Session::Synthetic { .. } => false,
        }
    }

    /// Where this session's transaction stands. It's current once a query has
    /// ended, whether it finished, failed or was canceled; while one runs, it
    /// may lag behind the statements already done, see [`Transaction::unsettled`].
    pub fn transaction(&self) -> Transaction {
        let tx = match self {
            Session::Pg(pg) => pg.tx.get(),
            Session::Mysql(my) => my.tx.get(),
            Session::Sqlite(lite) => lite.tx.get(),
            Session::Synthetic { .. } => Transaction::default(),
        };
        if tx.is_open() && self.is_closed() { Transaction { state: TxState::Lost, ..Default::default() } } else { tx }
    }

    /// Whether it can hold a transaction open.
    pub fn has_transactions(&self) -> bool {
        !matches!(self, Session::Synthetic { .. })
    }

    /// Begins, commits or rolls back this session's transaction.
    ///
    /// # Errors
    /// When the database refuses, or there's nothing it could apply to: beginning
    /// one in MySQL would commit the one already open, and Postgres answers a
    /// commit of a failed one by rolling back, as if it had worked.
    pub async fn transact(&self, command: TxCommand) -> Result<(), String> {
        let sql = match (command, self.transaction().state) {
            (_, TxState::Lost) => return Err("The connection was lost, and the transaction with it.".into()),
            (TxCommand::Begin, TxState::Open | TxState::Failed) => return Err("A transaction is already open.".into()),
            (TxCommand::Commit, TxState::Failed) => return Err(FAILED.into()),
            (TxCommand::Begin, _) if matches!(self, Session::Mysql(_)) => "start transaction",
            (TxCommand::Begin, _) => "begin",
            (TxCommand::Commit, _) => "commit",
            (TxCommand::Rollback, _) => "rollback",
        };
        // Without a limit: a commit that's stopped may or may not have happened.
        crate::schema::collect(self.clone().with_timeout(None).query(sql.into())).await.map(|_| ())
    }

    /// Runs `statements`, all of them, or none if one fails. With a transaction
    /// open they become part of it, neither committed nor able to undo the rest
    /// of it; otherwise they commit.
    pub async fn apply(&self, statements: Vec<String>) -> Result<(), String> {
        self.apply_within(statements, self.transaction()).await
    }

    /// Like [`Session::apply`], for work prepared since `before` was looked up:
    /// if a transaction was open then, fails unless it still is.
    pub async fn apply_within(&self, statements: Vec<String>, before: Transaction) -> Result<(), String> {
        if self.is_read_only() {
            return Err("This connection is read-only.".into());
        }
        if before.state == TxState::Failed {
            return Err(FAILED.into());
        }
        let sql = statements.join(";\n");
        let result = match self {
            Session::Pg(pg) => pg.execute_atomically(sql, before).await,
            Session::Mysql(my) => my.execute_atomically(sql, before).await,
            Session::Sqlite(lite) => lite.execute_atomically(sql, before).await,
            Session::Synthetic { .. } => Err("Generated rows can't be edited.".into()),
        };
        // A deadlock, for one, undoes more than the statement that met it.
        result.map_err(|e| if e != transaction::GONE && self.transaction().ended_since(&before) { format!("{e}\n{ENDED}") } else { e })
    }
}

const FAILED: &str = "Transaction failed. Roll back to continue.";
/// Added to an error that took the open transaction with it.
pub const ENDED: &str = "The entire transaction was rolled back.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::{ServerSettings, SslMode};
    use crate::query::RT;
    use crate::{ClientCert, Trust};
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yadbc-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("connections.toml")
    }

    /// YADBC_TEST_PG: lists the server's databases and switches to another,
    /// keeping the connection's settings (read-only here).
    #[test]
    fn switches_postgres_databases() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let pg = Session::Pg(RT.block_on(Pg::connect_url(&url)).unwrap());
        let _ = RT.block_on(pg.apply(vec!["drop database if exists yadbc_other".into()]));
        RT.block_on(pg.apply(vec!["create database yadbc_other".into()])).unwrap();
        let (current, all) = RT.block_on(pg.databases()).unwrap().unwrap();
        assert_eq!(current, "postgres");
        assert!(all.iter().any(|name| name == "yadbc_other") && !all.iter().any(|d| d.starts_with("template")), "{all:?}");

        let mut config: tokio_postgres::Config = url.parse().unwrap();
        config.options("-c default_transaction_read_only=on");
        let read_only = Session::Pg(RT.block_on(Pg::connect(config, &Trust::System)).unwrap());
        let other = RT.block_on(read_only.with_database("yadbc_other")).unwrap();
        let rs = RT.block_on(crate::schema::collect(other.query("select current_database()".into()))).unwrap();
        assert_eq!(rs.get(0, 0), Some("yadbc_other"));
        assert!(other.is_read_only());
        drop(other);
        assert!(RT.block_on(Session::Sqlite(crate::Sqlite::new(String::new())).databases()).is_none());
        RT.block_on(pg.apply(vec!["drop database yadbc_other".into()])).unwrap();
    }

    /// A read-only connection refuses writes and edits, scripts of reads still run,
    /// and for Postgres a forked session (a new tab) is read-only too.
    #[test]
    fn read_only_connections_refuse_writes() {
        use crate::schema::collect;
        let check = |session: &Session| {
            assert!(session.is_read_only());
            let reads = RT.block_on(collect(session.query("select 1; select 2".into())));
            assert!(reads.is_ok(), "{:?}", reads.err());
            let write = RT.block_on(collect(session.query("create table yadbc_ro (x int)".into())));
            let error = write.err().expect("the write is refused");
            assert!(error.contains("read"), "{error}");
            assert_eq!(RT.block_on(session.apply(vec!["select 1".into()])).unwrap_err(), "This connection is read-only.");
        };

        let path = tmp("read-only").with_file_name("t.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (x int)").unwrap();
        let mut conn = Connection::new("lite".into(), Kind::Sqlite { path: path.to_string_lossy().into() });
        conn.read_only = true;
        check(&RT.block_on(Session::open(&conn, None, None)).unwrap());

        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let config: tokio_postgres::Config = url.parse().unwrap();
        // Windows has no Unix-socket hosts, so there the pattern can't fail.
        #[cfg_attr(windows, allow(irrefutable_let_patterns))]
        let tokio_postgres::config::Host::Tcp(host) = &config.get_hosts()[0] else { panic!("TCP host") };
        let pg = ServerSettings {
            host: host.clone(),
            port: config.get_ports()[0],
            user: config.get_user().unwrap().into(),
            database: config.get_dbname().unwrap_or_default().into(),
            ssl_mode: SslMode::Disable,
            ..ServerSettings::default()
        };
        let password = config.get_password().map(|p| String::from_utf8_lossy(p).into_owned());
        let mut conn = Connection::new("pg".into(), Kind::Postgres(pg));
        conn.read_only = true;
        let session = RT.block_on(Session::open(&conn, password, None)).unwrap();
        check(&session);
        check(&RT.block_on(session.fork()).unwrap());
    }

    /// What a confirmation names: Postgres's own database, SQLite's file, and in
    /// MySQL wherever the last `use` went.
    #[test]
    fn names_the_database_statements_reach() {
        let current = |s: &Session| RT.block_on(s.current_database()).unwrap();
        assert_eq!(current(&Session::Sqlite(crate::Sqlite::new("/data/shop.db"))).as_deref(), Some("shop.db"));
        if let Ok(url) = std::env::var("YADBC_TEST_PG") {
            assert_eq!(current(&Session::Pg(RT.block_on(Pg::connect_url(&url)).unwrap())).as_deref(), Some("postgres"));
        }
        if let Ok(url) = std::env::var("YADBC_TEST_MYSQL") {
            let session = Session::Mysql(RT.block_on(Mysql::connect_url(&url)).unwrap());
            assert_eq!(current(&session), None, "none chosen yet");
            RT.block_on(crate::schema::collect(session.query("use information_schema".into()))).unwrap();
            assert_eq!(current(&session).as_deref(), Some("information_schema"));
        }
    }

    /// YADBC_TEST_MYSQL: a read-only MySQL connection, and a forked one, refuse writes.
    #[test]
    fn mysql_read_only_connections_refuse_writes() {
        let Ok(url) = std::env::var("YADBC_TEST_MYSQL") else { return };
        crate::tests::mysql().unwrap();
        let opts = mysql_async::Opts::from_url(&url).unwrap();
        let settings = crate::connections::ServerSettings {
            host: opts.ip_or_hostname().into(),
            port: opts.tcp_port(),
            user: opts.user().unwrap().into(),
            database: "yadbc_test".into(),
            ssl_mode: SslMode::Disable,
            ..crate::connections::ServerSettings::default()
        };
        let mut conn = Connection::new("my".into(), Kind::Mysql(settings));
        conn.read_only = true;
        let session = RT.block_on(Session::open(&conn, opts.pass().map(String::from), None)).unwrap();
        for session in [session.clone(), RT.block_on(session.fork()).unwrap()] {
            assert!(session.is_read_only());
            assert!(RT.block_on(crate::schema::collect(session.query("select 1; select 2".into()))).is_ok());
            let error = RT.block_on(crate::schema::collect(session.query("create table yadbc_ro (x int)".into()))).err().expect("refused");
            assert!(error.contains("READ ONLY"), "{error}");
        }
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
            let settings = ServerSettings {
                host: "127.0.0.1".into(),
                port: 55434,
                user: user.into(),
                database: "postgres".into(),
                ssl_mode: SslMode::Require,
                trust: Trust::CaFile(format!("{dir}/ca.pem")),
                client_cert: cert.map(|(c, k)| ClientCert { cert: format!("{dir}/{c}"), key: format!("{dir}/{k}") }),
                password_command: command.map(str::to_string),
                ..ServerSettings::default()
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
        // The transaction's state and cancel work through TLS too.
        let session = Session::Pg(RT.block_on(Pg::connect(config.clone(), &Trust::Insecure)).unwrap());
        RT.block_on(session.transact(TxCommand::Begin)).unwrap();
        assert_eq!(session.transaction().state, TxState::Open);
        let slow = session.query("select pg_sleep(30)".into());
        std::thread::sleep(std::time::Duration::from_millis(200));
        slow.cancel();
        assert_eq!(RT.block_on(crate::schema::collect(slow)).err().as_deref(), Some("canceled"));
        assert_eq!(session.transaction().state, TxState::Failed);
        assert!(connect(Trust::CaFile("/nonexistent.pem".into())).unwrap_err().contains("CA file"));
    }
}
