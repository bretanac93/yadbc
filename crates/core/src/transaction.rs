//! Where a session's transaction stands, as the database reports it: the drivers
//! note it from what the server says, so SQL typed by hand and commits the
//! database makes on its own count too.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum TxState {
    /// None open: each statement commits on its own.
    #[default]
    AutoCommit,
    /// None open, but the next statement opens one: MySQL's `set autocommit = 0`.
    Manual,
    Open,
    /// Postgres: a statement failed, and only a rollback is accepted.
    Failed,
    /// The connection closed with one open, which the server rolls back.
    Lost,
}

/// A session's transaction, and when it began.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Transaction {
    pub state: TxState,
    /// While one is open or failed.
    pub since: Option<Instant>,
    /// A run under way may have opened one that the server hasn't told of yet:
    /// MySQL reports the state only as each statement ends.
    pub unsettled: bool,
}

impl Transaction {
    /// Holds work that closing the connection would lose.
    pub fn is_open(&self) -> bool {
        matches!(self.state, TxState::Open | TxState::Failed)
    }

    /// Closing the connection now loses a transaction, or may.
    pub fn may_be_open(&self) -> bool {
        self.is_open() || self.unsettled
    }

    /// Fails if `self` was open and it isn't the one open `now`: what was meant
    /// for it must not commit on its own.
    pub(crate) fn check_same(&self, now: &Transaction) -> Result<(), String> {
        if self.is_open() && now.since != self.since { Err(GONE.into()) } else { Ok(()) }
    }

    /// Statements run now stay uncommitted until a commit.
    pub(crate) fn holds_writes(&self) -> bool {
        matches!(self.state, TxState::Open | TxState::Manual)
    }

    /// Whether the transaction open `before` is over, though the connection isn't.
    pub fn ended_since(&self, before: &Transaction) -> bool {
        before.is_open() && !self.is_open() && self.state != TxState::Lost
    }

    fn set(&mut self, state: TxState, now: Instant) {
        self.state = state;
        self.since = if self.is_open() { self.since.or(Some(now)) } else { None };
    }
}

/// What to do with a transaction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TxCommand {
    Begin,
    Commit,
    Rollback,
}

/// The transaction a driver keeps up to date, shared by a session's clones.
#[derive(Clone, Debug, Default)]
pub(crate) struct Tracker(Arc<Mutex<Transaction>>);

impl Tracker {
    pub(crate) fn get(&self) -> Transaction {
        *self.0.lock().expect("no panic while it's held")
    }

    pub(crate) fn set(&self, state: TxState) {
        self.0.lock().expect("no panic while it's held").set(state, Instant::now());
    }

    /// A new one began, even if the last look found another still open.
    pub(crate) fn begin(&self) {
        let mut tx = self.0.lock().expect("no panic while it's held");
        (tx.state, tx.since) = (TxState::Open, Some(Instant::now()));
    }

    pub(crate) fn set_unsettled(&self, unsettled: bool) {
        self.0.lock().expect("no panic while it's held").unsettled = unsettled;
    }
}

/// What an operation that was canceled returns.
pub(crate) const CANCELED: &str = "Canceled.";
/// The transaction that work was meant for is over.
pub(crate) const GONE: &str = "Transaction ended. No changes were made.";

/// A savepoint around a grid save or a measured plan inside the user's
/// transaction. Its name is new each time: MySQL replaces one of the same name.
pub(crate) struct Step(String);

impl Step {
    pub(crate) fn new() -> Self {
        static RUN: LazyLock<u128> = LazyLock::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(format!("yadbc_{:x}_{}", *RUN, NEXT.fetch_add(1, Ordering::Relaxed)))
    }

    pub(crate) fn begin(&self) -> String {
        format!("savepoint {}", self.0)
    }

    pub(crate) fn release(&self) -> String {
        format!("release savepoint {}", self.0)
    }

    /// Undoes what came after it, leaving it in place: release it next.
    pub(crate) fn undo(&self) -> String {
        format!("rollback to savepoint {}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_clock_runs_from_begin_until_the_end() {
        let start = Instant::now();
        let later = start + Duration::from_secs(5);
        let mut tx = Transaction::default();
        tx.set(TxState::Open, start);
        tx.set(TxState::Open, later);
        assert_eq!(tx.since, Some(start), "another statement in it");
        tx.set(TxState::Failed, later);
        assert_eq!((tx.is_open(), tx.since), (true, Some(start)), "failing doesn't end it");
        tx.set(TxState::AutoCommit, later);
        assert_eq!(tx, Transaction::default());
        tx.set(TxState::Manual, later);
        assert_eq!((tx.is_open(), tx.since), (false, None), "nothing to lose yet");
    }

    use crate::edit::Change;
    use crate::query::RT;
    use crate::schema::collect;
    use crate::{Event, Session};

    fn run(session: &Session, sql: &str) -> Result<crate::ResultSet, String> {
        RT.block_on(collect(session.query(sql.into())))
    }

    fn state(session: &Session) -> TxState {
        session.transaction().state
    }

    fn insert(id: &str) -> Change {
        Change::Insert { values: vec![("id".into(), Some(id.into()))] }
    }

    /// What every driver must do, on two sessions like two tabs. `t` is an empty
    /// table in `schema` with an integer key `id`; `endless` selects {N} rows,
    /// `forever` streams more than anyone reads and `slow` returns 0 after a while.
    fn transactions(a: &Session, schema: &str, endless: &str, forever: &str, slow: &str) {
        let b = RT.block_on(a.fork()).unwrap();
        let t = a.dialect().table(schema, "t");
        let ids = |s: &Session| {
            let rs = run(s, &format!("select id from {t} order by id")).unwrap();
            (0..rs.rows()).map(|r| rs.get(r, 0).unwrap().to_string()).collect::<Vec<_>>()
        };
        let transact = |command| RT.block_on(a.transact(command));
        let save = |ids: &[&str]| {
            let changes: Vec<Change> = ids.iter().map(|id| insert(id)).collect();
            RT.block_on(a.save(schema, "t", &changes))
        };
        assert_eq!(a.transaction(), Transaction::default());

        // A save refused before anything is sent leaves the transaction as it was.
        transact(TxCommand::Begin).unwrap();
        let keyless = Change::Delete { key: vec![("id".into(), None)] };
        assert!(RT.block_on(a.save(schema, "t", &[keyless])).is_err());
        assert_eq!(state(a), TxState::Open);
        transact(TxCommand::Rollback).unwrap();

        // The other tab sees nothing until the commit, and has no transaction itself.
        transact(TxCommand::Begin).unwrap();
        assert_eq!(state(a), TxState::Open);
        assert!(transact(TxCommand::Begin).is_err(), "it would commit this one in MySQL");
        run(a, &format!("insert into {t} (id) values (1)")).unwrap();
        assert_eq!((ids(a), ids(&b)), (vec!["1".to_string()], vec![]));
        assert_eq!((state(a), state(&b)), (TxState::Open, TxState::AutoCommit));
        transact(TxCommand::Rollback).unwrap();
        assert_eq!((state(a), ids(a).len()), (TxState::AutoCommit, 0));

        // Typed by hand, in one run or several.
        run(a, &format!("begin; insert into {t} (id) values (1)")).unwrap();
        assert_eq!(state(a), TxState::Open);
        run(a, "commit").unwrap();
        assert_eq!((state(a), ids(&b).len()), (TxState::AutoCommit, 1));
        run(a, &format!("begin; insert into {t} (id) values (2); rollback")).unwrap();
        assert_eq!((state(a), ids(a).len()), (TxState::AutoCommit, 1));

        // A grid save joins it. One that fails undoes itself and nothing else.
        transact(TxCommand::Begin).unwrap();
        save(&["2"]).unwrap();
        assert!(save(&["3", "1"]).is_err(), "1 is taken");
        assert_eq!((state(a), ids(a)), (TxState::Open, vec!["1".to_string(), "2".into()]));
        // So does measuring a plan, whether or not it works.
        RT.block_on(crate::explain::explain(a, &format!("select * from {t}"), &a.stopper())).unwrap();
        assert!(RT.block_on(crate::explain::explain(a, "select * from nope", &a.stopper())).is_err());
        assert_eq!((state(a), ids(a).len(), ids(&b).len()), (TxState::Open, 2, 1));
        transact(TxCommand::Rollback).unwrap();
        assert_eq!(ids(a), ["1"], "the save went with it");
        save(&["2"]).unwrap();
        assert_eq!((state(a), ids(&b).len()), (TxState::AutoCommit, 2), "without one it commits");

        // After an error Postgres takes only a rollback; the others carry on.
        transact(TxCommand::Begin).unwrap();
        run(a, &format!("insert into {t} (id) values (3)")).unwrap();
        assert!(run(a, "select * from nope").is_err());
        if matches!(a, Session::Pg(_)) {
            assert_eq!(state(a), TxState::Failed);
            assert!(transact(TxCommand::Commit).unwrap_err().contains("Roll back to continue"));
            assert!(save(&["4"]).unwrap_err().contains("Roll back to continue"));
            transact(TxCommand::Rollback).unwrap();
        } else {
            assert_eq!(state(a), TxState::Open);
            transact(TxCommand::Commit).unwrap();
            run(a, &format!("delete from {t} where id = 3")).unwrap();
        }
        assert_eq!((state(a), ids(a).len()), (TxState::AutoCommit, 2), "and works again");

        // Several statements at once inside it, all of them or up to a failing one.
        transact(TxCommand::Begin).unwrap();
        let script = format!("insert into {t} (id) values (3); select 1 as one; select id from {t}");
        assert_eq!(run(a, &script).unwrap().rows(), 3);
        assert_eq!((state(a), ids(&b).len()), (TxState::Open, 2));
        assert!(run(a, &format!("insert into {t} (id) values (4); select * from nope; insert into {t} (id) values (5)")).is_err());
        let after = if matches!(a, Session::Pg(_)) { TxState::Failed } else { TxState::Open };
        assert_eq!(state(a), after);
        transact(TxCommand::Rollback).unwrap();
        assert_eq!((state(a), ids(a).len()), (TxState::AutoCommit, 2));

        // Stopping a query: interrupted, or its rows left unread.
        let stopped = |stop: fn(&crate::Query)| {
            transact(TxCommand::Begin).unwrap();
            run(a, &format!("insert into {t} (id) values (3)")).unwrap();
            let query = a.query(endless.replace("{N}", "300000"));
            while !matches!(query.events.recv_blocking().unwrap(), Event::Rows(_)) {}
            stop(&query);
            let error = RT.block_on(collect(query)).err();
            let after = state(a);
            transact(TxCommand::Rollback).unwrap();
            assert_eq!(ids(a).len(), 2);
            (error, after)
        };
        let canceled = Some("canceled".to_string());
        assert_eq!(stopped(crate::Query::skip_rest), (canceled.clone(), TxState::Open));
        let expected = if matches!(a, Session::Pg(_)) { TxState::Failed } else { TxState::Open };
        assert_eq!(stopped(crate::Query::cancel), (canceled, expected));

        // Paused at the row cap, with a transaction the same script opened.
        let query = a.query(format!("begin; {}", endless.replace("{N}", "300000")));
        while !matches!(query.events.recv_blocking().unwrap(), Event::Rows(_)) {}
        assert_eq!(state(a), TxState::Open);
        query.skip_rest();
        let _ = RT.block_on(collect(query));
        transact(TxCommand::Rollback).unwrap();

        // Skipping rows that never end can still be canceled, and then rolled back.
        transact(TxCommand::Begin).unwrap();
        let query = a.query(forever.into());
        while !matches!(query.events.recv_blocking().unwrap(), Event::Rows(_)) {}
        query.skip_rest();
        std::thread::sleep(Duration::from_millis(100));
        query.cancel();
        assert_eq!(RT.block_on(collect(query)).err().as_deref(), Some("canceled"));
        transact(TxCommand::Rollback).unwrap();
        assert_eq!(state(a), TxState::AutoCommit);

        // Canceling a query that waits its turn leaves the one running alone.
        let running = a.query(slow.into());
        std::thread::sleep(Duration::from_millis(100));
        let waiting = a.query(format!("insert into {t} (id) values (50)"));
        waiting.cancel();
        assert_eq!(RT.block_on(collect(waiting)).err().as_deref(), Some("canceled"));
        assert!(running.events.sender_count() > 0, "it didn't wait for the one running");
        assert_eq!(RT.block_on(collect(running)).unwrap().get(0, 0), Some("0"));
        assert_eq!(ids(a).len(), 2);

        // A save takes its turn too, and finishes though nobody waits for it.
        transact(TxCommand::Begin).unwrap();
        let running = a.query(slow.into());
        std::thread::sleep(Duration::from_millis(100));
        let changes = [insert("3")];
        let gave_up = RT.block_on(async { tokio::time::timeout(Duration::from_millis(50), a.save(schema, "t", &changes)).await });
        assert!(gave_up.is_err(), "it waits for the query");
        transact(TxCommand::Commit).unwrap();
        assert_eq!(RT.block_on(collect(running)).unwrap().get(0, 0), Some("0"));
        assert_eq!((state(a), ids(&b).len()), (TxState::AutoCommit, 3));
        run(a, &format!("delete from {t} where id = 3")).unwrap();

        // An import whose transaction has ended doesn't commit on its own.
        let rows = [vec![Some("id".to_string())], vec![Some("4".into())]];
        transact(TxCommand::Begin).unwrap();
        let within = a.transaction();
        transact(TxCommand::Rollback).unwrap();
        assert_eq!(RT.block_on(a.import(schema, "t", &rows, within)).unwrap_err(), GONE);
        transact(TxCommand::Begin).unwrap();
        assert_eq!(RT.block_on(a.import(schema, "t", &rows, within)).unwrap_err(), GONE, "nor joins the next one");
        RT.block_on(a.import(schema, "t", &rows, a.transaction())).unwrap();
        transact(TxCommand::Rollback).unwrap();
        assert_eq!(ids(&b).len(), 2);

        // Savepoints of the user's own survive a save and a plan, good or bad.
        run(a, &format!("begin; insert into {t} (id) values (3); savepoint yadbc_step")).unwrap();
        save(&["4"]).unwrap();
        assert!(save(&["1"]).is_err());
        RT.block_on(crate::explain::explain(a, &format!("select * from {t}"), &a.stopper())).unwrap();
        run(a, "rollback to savepoint yadbc_step").unwrap();
        assert_eq!((state(a), ids(a).len()), (TxState::Open, 3));
        transact(TxCommand::Rollback).unwrap();

        // Closing a tab rolls back: a commit still waiting its turn is never sent.
        let closing = RT.block_on(a.fork()).unwrap();
        run(&closing, &format!("begin; insert into {t} (id) values (3)")).unwrap();
        let running = closing.query(slow.into());
        std::thread::sleep(Duration::from_millis(100));
        let commit = closing.query("commit".into());
        drop((closing, running, commit));
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(ids(a).len(), 2);

        // So does one with rows still coming, or it would keep its locks.
        let closing = RT.block_on(a.fork()).unwrap();
        run(&closing, &format!("begin; insert into {t} (id) values (3)")).unwrap();
        let query = closing.query(forever.into());
        while !matches!(query.events.recv_blocking().unwrap(), Event::Rows(_)) {}
        drop((closing, query));
        let inserted = RT.block_on(async {
            tokio::time::timeout(Duration::from_secs(4), a.save(schema, "t", &[insert("3")])).await.expect("the lock is gone")
        });
        inserted.unwrap();
        run(a, &format!("delete from {t} where id = 3")).unwrap();
    }

    /// Canceling a plan undoes what it measured and leaves the transaction as it was.
    fn explain_canceled(a: &Session, sql: &str) {
        run(a, "begin").unwrap();
        let stopper = a.stopper();
        let started = Instant::now();
        std::thread::scope(|scope| {
            let plan = scope.spawn(|| RT.block_on(crate::explain::explain(a, sql, &stopper)));
            std::thread::sleep(Duration::from_millis(200));
            stopper.cancel();
            assert_eq!(plan.join().unwrap().unwrap_err(), CANCELED);
        });
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(state(a), TxState::Open);
        RT.block_on(a.transact(TxCommand::Commit)).unwrap();
    }

    #[test]
    fn steps_never_share_a_name() {
        assert_ne!(Step::new().begin(), Step::new().begin());
    }

    #[test]
    fn sqlite_transactions() {
        let dir = std::env::temp_dir().join(format!("yadbc-tx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (id integer primary key)").unwrap();
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let rows = "with recursive g(n) as (select 1 union all select n + 1 from g where n < {N}) select n from g";
        let slow = "with recursive g(n) as (select 1 union all select n + 1 from g where n < 3000000) select count(*) * 0 from g";
        transactions(&session, "main", rows, &rows.replace("{N}", "1000000000000"), slow);
        // Only inserts, updates and deletes count rows.
        let affected = |sql: &str| {
            let query = session.query(sql.into());
            loop {
                if let Event::Done { rows, .. } = query.events.recv_blocking().unwrap() {
                    return rows;
                }
            }
        };
        assert_eq!(affected("insert into t values (80), (81)"), 2);
        assert_eq!((affected("create table u (y)"), affected("drop table u")), (0, 0));
        assert_eq!((affected("delete from t where id = 99"), affected("delete from t where id >= 80")), (0, 2));

        // DDL is part of it, and closing the tab undoes it.
        run(&session, "begin; create table later (x)").unwrap();
        assert_eq!(state(&session), TxState::Open);
        let other = RT.block_on(session.fork()).unwrap();
        drop(session);
        assert!(run(&other, "select * from later").is_err());
        drop(other);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Another file renamed over the open one, as a restore or a sync does.
    #[cfg(unix)]
    #[test]
    fn a_replaced_sqlite_file_is_opened_again() {
        let dir = std::env::temp_dir().join(format!("yadbc-replaced-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let replace = |value: i32| {
            let new = dir.join("new.db");
            rusqlite::Connection::open(&new).unwrap().execute_batch(&format!("create table t (x); insert into t values ({value})")).unwrap();
            std::fs::rename(new, &path).unwrap();
        };
        replace(1);
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let x = || run(&session, "select x from t").unwrap().get(0, 0).unwrap().to_string();
        assert_eq!(x(), "1");
        replace(2);
        assert_eq!(x(), "2");

        run(&session, "begin; update t set x = 20").unwrap();
        replace(3);
        for sql in ["select x from t", "update t set x = 21", "commit", "/* keep */ -- it\n end", "; commit", "\u{feff}commit", "/* rollback */ commit"] {
            assert!(run(&session, sql).err().unwrap().contains("replaced"), "{sql}");
        }
        assert!(RT.block_on(session.apply(vec!["update t set x = 21".into()])).unwrap_err().contains("replaced"));
        assert_eq!(state(&session), TxState::Open);
        run(&session, "; -- undo\n rollback").unwrap();
        assert_eq!(x(), "3");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pg_transactions() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        run(&session, "drop schema if exists yadbc_tx cascade; create schema yadbc_tx; create table yadbc_tx.t (id int primary key)").unwrap();
        let slow = "select 0 from pg_sleep(0.6)";
        transactions(&session, "yadbc_tx", "select g from generate_series(1, {N}) g", "select generate_series(1, 1000000000000)", slow);

        // A plan nobody waits for still undoes what it measured, before the next query.
        run(&session, "begin").unwrap();
        let measured = "insert into yadbc_tx.t select 70 from pg_sleep(0.3)";
        let gave_up = RT.block_on(async { tokio::time::timeout(Duration::from_millis(50), crate::explain::explain(&session, measured, &session.stopper())).await });
        assert!(gave_up.is_err());
        assert_eq!(run(&session, "select * from yadbc_tx.t where id = 70").unwrap().rows(), 0);
        RT.block_on(session.transact(TxCommand::Commit)).unwrap();
        assert_eq!(run(&session, "select * from yadbc_tx.t where id = 70").unwrap().rows(), 0);

        explain_canceled(&session, "insert into yadbc_tx.t select 70 from pg_sleep(5)");
        assert_eq!(run(&session, "select * from yadbc_tx.t where id = 70").unwrap().rows(), 0);

        // The next transaction of a chain has a clock of its own.
        run(&session, "begin").unwrap();
        let first = session.transaction();
        run(&session, "commit and chain").unwrap();
        assert_eq!(state(&session), TxState::Open);
        assert_ne!(session.transaction().since, first.since);
        run(&session, "rollback").unwrap();

        // A commit can't get in between a save's statements while one waits for a lock.
        let other = RT.block_on(session.fork()).unwrap();
        run(&session, "begin").unwrap();
        run(&other, "begin; insert into yadbc_tx.t values (71)").unwrap();
        let saving = std::thread::spawn({
            let session = session.clone();
            move || RT.block_on(session.save("yadbc_tx", "t", &[insert("71")]))
        });
        std::thread::sleep(Duration::from_millis(150));
        let committing = std::thread::spawn({
            let session = session.clone();
            move || RT.block_on(session.transact(TxCommand::Commit))
        });
        std::thread::sleep(Duration::from_millis(150));
        run(&other, "rollback").unwrap();
        saving.join().unwrap().unwrap();
        committing.join().unwrap().unwrap();
        assert_eq!(run(&other, "delete from yadbc_tx.t where id = 71 returning id").unwrap().rows(), 1);
        // Noting the state takes no snapshot: this is refused after any query.
        run(&session, "begin").unwrap();
        run(&session, "set transaction isolation level serializable").unwrap();
        run(&session, "create table yadbc_tx.later (x int)").unwrap();
        assert_eq!(state(&session), TxState::Open, "DDL is part of it");
        // A commit that fails ends it.
        run(&session, "rollback; create table yadbc_tx.c (id int references yadbc_tx.t deferrable initially deferred)").unwrap();
        run(&session, "begin; insert into yadbc_tx.c values (99)").unwrap();
        assert!(RT.block_on(session.transact(TxCommand::Commit)).is_err());
        assert_eq!(state(&session), TxState::AutoCommit);

        run(&session, "begin").unwrap();
        let admin = RT.block_on(session.fork()).unwrap();
        let pid = run(&session, "select pg_backend_pid()").unwrap().get(0, 0).unwrap().to_string();
        run(&admin, &format!("select pg_terminate_backend({pid})")).unwrap();
        lost(&session);
        run(&admin, "drop schema yadbc_tx cascade").unwrap();
    }

    /// The connection was closed with a transaction open: it says so, and a new
    /// session starts clean.
    fn lost(session: &Session) {
        let _ = run(session, "select 1");
        let _ = run(session, "select 1");
        assert_eq!(state(session), TxState::Lost);
        assert!(!session.transaction().is_open(), "nothing left to guard");
        assert!(RT.block_on(session.transact(TxCommand::Commit)).unwrap_err().contains("lost"));
        let again = RT.block_on(session.fork()).unwrap();
        run(&again, "select 1").unwrap();
        assert_eq!(state(&again), TxState::AutoCommit);
    }

    #[test]
    fn mysql_transactions() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        run(&session, "drop database if exists yadbc_tx; create database yadbc_tx; create table yadbc_tx.t (id int primary key)").unwrap();
        run(&session, "set cte_max_recursion_depth = 1000000").unwrap();
        let rows = "with recursive g(n) as (select 1 union all select n + 1 from g where n < {N}) select n from g";
        // A hash join would take a while to build before the first row.
        let forever = "with recursive g(n) as (select 1 union all select n + 1 from g where n < 1000) select /*+ no_bnl() */ 1 from g a, g b, g c, g d";
        transactions(&session, "yadbc_tx", rows, forever, "select sleep(0.6)");

        // The server only ever says that one is open, not that it's the next one.
        for next in ["commit and chain", "rollback and chain", "start transaction"] {
            RT.block_on(session.transact(TxCommand::Begin)).unwrap();
            let before = session.transaction();
            run(&session, "select 1").unwrap();
            assert_eq!(session.transaction(), before);
            run(&session, next).unwrap();
            assert_eq!(state(&session), TxState::Open);
            let late = session.apply_within(vec!["insert into yadbc_tx.t values (900)".into()], before);
            assert_eq!(RT.block_on(late).unwrap_err(), GONE, "{next}");
            RT.block_on(session.transact(TxCommand::Rollback)).unwrap();
        }
        // Set beforehand, a plain commit begins the next one too.
        run(&session, "set completion_type = 'CHAIN'").unwrap();
        RT.block_on(session.transact(TxCommand::Begin)).unwrap();
        let before = session.transaction();
        for same in ["savepoint s", "rollback to savepoint s", "select 1 as start"] {
            run(&session, same).unwrap();
            assert_eq!(session.transaction(), before, "{same}");
        }
        run(&session, "commit").unwrap();
        assert_eq!(state(&session), TxState::Open);
        let late = session.apply_within(vec!["insert into yadbc_tx.t values (900)".into()], before);
        assert_eq!(RT.block_on(late).unwrap_err(), GONE);
        run(&session, "set completion_type = 'NO_CHAIN'").unwrap();
        RT.block_on(session.transact(TxCommand::Rollback)).unwrap();

        // Closing asks while a run may have opened one: known once its statement
        // ends, only suspected inside a procedure.
        let during = |sql: &str| {
            let query = session.query(sql.into());
            std::thread::sleep(Duration::from_millis(200));
            let tx = session.transaction();
            RT.block_on(collect(query)).unwrap();
            assert!(!session.transaction().unsettled);
            run(&session, "rollback").unwrap();
            (tx.state, tx.may_be_open())
        };
        assert_eq!(during("start transaction; insert into yadbc_tx.t values (60); select sleep(0.6)"), (TxState::Open, true));
        run(&session, "create procedure yadbc_tx.p() begin start transaction; select sleep(0.6); end").unwrap();
        assert_eq!(during("call yadbc_tx.p()"), (TxState::AutoCommit, true));
        assert_eq!(during("select sleep(0.6)"), (TxState::AutoCommit, false));
        // Without auto-commit, whatever follows a commit begins the next.
        run(&session, "set autocommit = 0; insert into yadbc_tx.t values (60)").unwrap();
        assert!(during("commit; update yadbc_tx.t set id = id where id = 60 and sleep(0.6) = 0").1);
        run(&session, "delete from yadbc_tx.t where id = 60; commit; set autocommit = 1").unwrap();
        explain_canceled(&session, "select sleep(5)");
        let ids = |s: &Session| run(s, "select id from yadbc_tx.t").unwrap().rows();
        let other = RT.block_on(session.fork()).unwrap();

        // DDL commits.
        run(&session, "begin; insert into yadbc_tx.t values (10)").unwrap();
        run(&session, "create table yadbc_tx.u (id int primary key)").unwrap();
        assert_eq!((state(&session), ids(&other)), (TxState::AutoCommit, 3));

        // With auto-commit off, the first statement opens one, and a save stays in it.
        run(&session, "set autocommit = 0").unwrap();
        assert_eq!(state(&session), TxState::Manual);
        RT.block_on(session.save("yadbc_tx", "t", &[insert("11")])).unwrap();
        assert_eq!((state(&session), ids(&other)), (TxState::Open, 3));
        RT.block_on(session.transact(TxCommand::Commit)).unwrap();
        assert_eq!((state(&session), ids(&other)), (TxState::Manual, 4));
        run(&session, "set autocommit = 1").unwrap();

        // A deadlock ends one of the two, which its session notices.
        for (s, id) in [(&session, 1), (&other, 2)] {
            run(s, &format!("begin; update yadbc_tx.t set id = id where id = {id}; select * from yadbc_tx.t where id = {id} for update")).unwrap();
        }
        let waiting = session.query("select * from yadbc_tx.t where id = 2 for update".into());
        let second = run(&other, "select * from yadbc_tx.t where id = 1 for update").is_err();
        if second {
            // The other's locks are gone, so this one goes through.
            assert!(RT.block_on(collect(waiting)).is_ok());
        } else {
            assert!(RT.block_on(collect(waiting)).is_err());
        }
        let (victim, survivor) = if second { (&other, &session) } else { (&session, &other) };
        assert_eq!((state(victim), state(survivor)), (TxState::AutoCommit, TxState::Open));
        run(survivor, "rollback").unwrap();

        run(&session, "begin").unwrap();
        let id = run(&session, "select connection_id()").unwrap().get(0, 0).unwrap().to_string();
        run(&other, &format!("kill {id}")).unwrap();
        lost(&session);
        run(&other, "drop database yadbc_tx").unwrap();
    }
}
