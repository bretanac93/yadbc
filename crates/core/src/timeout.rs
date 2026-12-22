//! A limit on how long a run waits for the database. Time a person spends on a
//! paused result doesn't count, nor does waiting for the session's turn.

use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::query::{Interrupt, RT, Turn};

/// How often a run that's over its limit is told to stop: an interrupt that
/// comes between two statements stops neither.
const AGAIN: Duration = Duration::from_secs(1);
/// How many times, before the connection is given up on.
const TRIES: u32 = if cfg!(test) { 3 } else { 30 };

/// The time a run has waited for the database.
#[derive(Default)]
pub(crate) struct Clock {
    time: Mutex<Time>,
    given_up: Notify,
}

#[derive(Default)]
struct Time {
    used: Duration,
    /// When `used` was last brought up to date; None before the run starts.
    since: Option<Instant>,
    /// The person has the result paused.
    held: bool,
    /// The rows wait for the reader.
    sending: bool,
    late: Option<Late>,
}

/// A run went over its limit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Late {
    /// The database was told to stop it.
    Stopped(Duration),
    /// It didn't, and the connection was closed.
    GivenUp(Duration),
}

impl Time {
    fn runs(&self) -> bool {
        !self.held && !self.sending
    }

    fn used(&self, now: Instant) -> Duration {
        self.used + self.since.filter(|_| self.runs()).map_or(Duration::ZERO, |since| now.saturating_duration_since(since))
    }

    fn change(&mut self, now: Instant, change: impl FnOnce(&mut Self)) {
        self.used = self.used(now);
        self.since = self.since.map(|_| now);
        change(self);
    }
}

impl Clock {
    pub(crate) fn hold(&self, held: bool) {
        self.time().change(Instant::now(), |t| t.held = held);
    }

    pub(crate) fn sending(&self, sending: bool) {
        self.time().change(Instant::now(), |t| t.sending = sending);
    }

    /// `work`'s result, or None once the connection has been given up on.
    pub(crate) async fn unless_given_up<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        use futures_util::future::{Either, select};
        match select(pin!(work), pin!(self.given_up.notified())).await {
            Either::Left((result, _)) => Some(result),
            Either::Right(_) => None,
        }
    }

    /// Whether the limit is what ended a run that failed. `interrupted`: the
    /// database says it was told to stop.
    pub(crate) fn late(&self, interrupted: bool) -> Option<Late> {
        self.time().late.filter(|late| interrupted || matches!(late, Late::GivenUp(_)))
    }

    fn time(&self) -> MutexGuard<'_, Time> {
        self.time.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl std::fmt::Display for Late {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Late::Stopped(limit) => write!(f, "Timed out after {} s.", limit.as_secs_f32()),
            Late::GivenUp(limit) => write!(
                f,
                "Timed out after {} s. The database didn't stop the run, so its connection was closed: \
                 it may or may not have taken effect.",
                limit.as_secs_f32()
            ),
        }
    }
}

/// Ends the watch over a run when dropped.
pub(crate) struct Watch(tokio::task::JoinHandle<()>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts the clock of the run that has its `turn` now, and stops the run once
/// it has waited for `limit`.
pub(crate) fn watch(turn: &Arc<Turn>, interrupt: &Arc<Interrupt>, limit: Option<Duration>) -> Option<Watch> {
    let limit = limit?;
    let (turn, interrupt) = (turn.clone(), interrupt.clone());
    turn.clock.time().since = Some(Instant::now());
    Some(Watch(RT.spawn(async move {
        loop {
            let (left, runs) = {
                let time = turn.clock.time();
                (limit.saturating_sub(time.used(Instant::now())), time.runs())
            };
            if left.is_zero() {
                break;
            }
            // Stopped clocks are looked at again now and then.
            tokio::time::sleep(if runs { left } else { left.max(Duration::from_millis(100)) }).await;
        }
        // The person stopped it, and may be keeping its transaction by letting
        // it finish: see `Query::skip_rest`.
        if turn.stopped() {
            return;
        }
        turn.clock.time().late = Some(Late::Stopped(limit));
        for _ in 0..TRIES {
            stop(&turn, &interrupt);
            tokio::time::sleep(AGAIN).await;
        }
        turn.clock.time().late = Some(Late::GivenUp(limit));
        interrupt.give_up();
        turn.clock.given_up.notify_one();
    })))
}

/// Stops a late run the way a cancel does. It isn't marked as canceled, so the
/// database's answer says whether it was stopped or had just finished.
fn stop(turn: &Turn, interrupt: &Interrupt) {
    turn.interrupt(interrupt);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::collect;
    use crate::{Event, Session, TxCommand, TxState};

    #[test]
    fn only_waiting_for_the_database_counts() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut time = Time::default();
        time.change(at(0), |t| t.held = true);
        time.change(at(5), |t| t.held = false);
        assert_eq!(time.used(at(9)), Duration::ZERO, "it hasn't started");
        time.since = Some(at(10));
        assert_eq!(time.used(at(12)), Duration::from_secs(2));
        time.change(at(12), |t| t.sending = true);
        time.change(at(20), |t| t.held = true);
        time.change(at(30), |t| t.sending = false);
        assert_eq!(time.used(at(40)), Duration::from_secs(2), "still held");
        time.change(at(50), |t| t.held = false);
        assert_eq!(time.used(at(51)), Duration::from_secs(3));
    }

    fn run(session: &Session, sql: &str) -> Result<crate::ResultSet, String> {
        RT.block_on(collect(session.query(sql.into())))
    }

    const LIMIT: Duration = Duration::from_millis(400);
    const LATE: &str = "Timed out after 0.4 s.";

    /// What every driver must do. `t` is an empty table with an integer key `id`;
    /// `slow` returns one number after far longer than the limit, `brief` one
    /// after 0.6 s, and `endless` never runs out of rows.
    fn timeouts(free: &Session, t: &str, slow: &str, brief: &str, endless: &str) {
        let s = free.clone().with_timeout(Some(LIMIT));
        let (pg, sqlite) = (matches!(s, Session::Pg(_)), matches!(s, Session::Sqlite(_)));
        let other = RT.block_on(free.fork()).unwrap();
        let saved = || run(&other, &format!("select id from {t}")).unwrap().rows();
        let late = |sql: &str| assert_eq!(run(&s, sql).err().as_deref(), Some(LATE), "{sql}");
        let transact = |command| RT.block_on(s.transact(command));
        let slow_insert = format!("insert into {t} (id) {}", slow.replacen("select count(*)", "select 5 + count(*)", 1));

        // On its own: the session works right after, and nothing hits the next query.
        late(slow);
        for _ in 0..20 {
            assert_eq!(run(&s, "select 1").unwrap().get(0, 0), Some("1"));
        }
        assert_eq!(s.transaction().state, TxState::AutoCommit);
        late(&slow_insert);
        assert_eq!(saved(), 0);
        // In a script, what went before is the database's to keep: Postgres runs it as one.
        late(&format!("insert into {t} (id) values (1); {slow}"));
        assert_eq!(saved(), usize::from(!pg));
        run(&s, &format!("delete from {t}")).unwrap();

        // Inside a transaction, a read and then a write.
        for (sql, after) in [(slow, TxState::Open), (slow_insert.as_str(), if sqlite { TxState::AutoCommit } else { TxState::Open })] {
            transact(TxCommand::Begin).unwrap();
            run(&s, &format!("insert into {t} (id) values (1)")).unwrap();
            late(sql);
            assert_eq!(s.transaction().state, if pg { TxState::Failed } else { after }, "{sql}");
            if s.transaction().is_open() {
                transact(TxCommand::Rollback).unwrap();
            }
            assert_eq!((s.transaction().state, saved()), (TxState::AutoCommit, 0));
        }

        // Saves and imports leave nothing, and only that much of a transaction.
        let apply = || RT.block_on(s.apply(vec![format!("insert into {t} (id) values (1)"), slow_insert.clone()]));
        assert_eq!(apply().unwrap_err(), LATE);
        assert_eq!((s.transaction().state, saved()), (TxState::AutoCommit, 0));
        transact(TxCommand::Begin).unwrap();
        run(&s, &format!("insert into {t} (id) values (2)")).unwrap();
        let error = apply().unwrap_err();
        if sqlite {
            // An interrupted write undoes the whole transaction there.
            assert_eq!(error, format!("{LATE}\n{}", crate::session::ENDED));
        } else {
            assert_eq!((error.as_str(), s.transaction().state), (LATE, TxState::Open));
            transact(TxCommand::Commit).unwrap();
        }
        assert_eq!(saved(), usize::from(!sqlite));
        RT.block_on(s.apply(vec![format!("delete from {t}")])).unwrap();
        if !sqlite {
            // Measuring a plan runs it; SQLite only plans.
            assert_eq!(RT.block_on(crate::explain::explain(&s, slow)).unwrap_err(), LATE);
        }
        assert_eq!(run(&s, "select 1").unwrap().rows(), 1);

        // Waiting for the turn doesn't count, nor does a result nobody reads.
        let running = free.query(brief.into());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(run(&s, "select 1").unwrap().rows(), 1);
        RT.block_on(collect(running)).unwrap();
        let held = s.query(slow.into());
        held.hold(true);
        std::thread::sleep(LIMIT * 2);
        assert!(held.events.sender_count() > 0 && held.events.len() <= 1, "still running: no more than its columns came");
        held.hold(false);
        assert_eq!(RT.block_on(collect(held)).err().as_deref(), Some(LATE));
        let paused = s.query(endless.into());
        while !matches!(paused.events.recv_blocking().unwrap(), Event::Rows(_)) {}
        std::thread::sleep(LIMIT * 2);
        while let Ok(event) = paused.events.try_recv() {
            assert!(matches!(event, Event::Rows(_)));
        }
        paused.cancel();
        assert_eq!(RT.block_on(collect(paused)).err().as_deref(), Some("canceled"), "not timed out");

        // Forks keep the limit, and clones their own.
        let fork = RT.block_on(s.fork()).unwrap();
        assert_eq!(run(&fork, slow).err().as_deref(), Some(LATE));
        assert!(run(free, brief).is_ok());
    }

    const ENDLESS: &str = "with recursive g(n) as (select 1 union all select n + 1 from g where n < {N}) select n from g";

    #[test]
    fn sqlite_timeouts() {
        let dir = std::env::temp_dir().join(format!("yadbc-late-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table t (id integer primary key)").unwrap();
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let count = |n: &str| ENDLESS.replace("{N}", n).replace("select n from g", "select count(*) from g");
        // As a subquery, for `insert into t select`.
        let slow = format!("select count(*) from ({})", ENDLESS.replace("{N}", "1000000000000"));
        timeouts(&session, "t", &slow, &count("3000000"), &ENDLESS.replace("{N}", "1000000000000"));
        drop(session);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pg_timeouts() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        run(&session, "drop schema if exists yadbc_late cascade; create schema yadbc_late; create table yadbc_late.t (id int primary key)").unwrap();
        timeouts(&session, "yadbc_late.t", "select count(*) from pg_sleep(60)", "select 0 from pg_sleep(0.6)", "select generate_series(1, 1000000000000)");
        run(&session, "drop schema yadbc_late cascade").unwrap();
        gives_up(session, &url, "select pg_sleep(60)");
    }

    #[test]
    fn mysql_timeouts() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        run(&session, "drop database if exists yadbc_late; create database yadbc_late; create table yadbc_late.t (id int primary key)").unwrap();
        // `sleep` returns early instead of failing.
        let slow = "select count(*) from information_schema.collations a, information_schema.collations b, information_schema.collations c, information_schema.collations d";
        let endless = "with recursive g(n) as (select 1 union all select n + 1 from g where n < 1000) select /*+ no_bnl() */ 1 from g a, g b, g c, g d";
        timeouts(&session, "yadbc_late.t", slow, "select sleep(0.6)", endless);
        run(&session, "drop database yadbc_late").unwrap();
        gives_up(session, &std::env::var("YADBC_TEST_MYSQL").unwrap(), "select sleep(60)");
    }

    /// A network that stops carrying anything, without closing: the session is
    /// given up on, says so, and a new one works.
    fn gives_up(direct: Session, url: &str, slow: &str) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (start, address) = url.split_once('@').unwrap();
        let (server, rest) = address.split_once('/').map_or((address, String::new()), |(s, r)| (s, format!("/{r}")));
        let listener = RT.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let url = format!("{start}@{}{rest}", listener.local_addr().unwrap());
        let (frozen, server) = (Arc::new(AtomicBool::new(false)), server.to_string());
        let proxy = RT.spawn({
            let frozen = frozen.clone();
            async move {
                while let Ok((client, _)) = listener.accept().await {
                    let (from_client, to_client) = client.into_split();
                    let (from_server, to_server) = tokio::net::TcpStream::connect(&server).await.unwrap().into_split();
                    for (mut from, mut to) in [(from_client, to_server), (from_server, to_client)] {
                        let frozen = frozen.clone();
                        tokio::spawn(async move {
                            let mut buffer = [0; 4096];
                            while let Ok(n @ 1..) = from.read(&mut buffer).await {
                                while frozen.load(Ordering::Relaxed) {
                                    tokio::time::sleep(Duration::from_millis(20)).await;
                                }
                                if to.write_all(&buffer[..n]).await.is_err() {
                                    break;
                                }
                            }
                        });
                    }
                }
            }
        });
        let connect = || match direct {
            Session::Pg(_) => Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap()),
            _ => Session::Mysql(RT.block_on(crate::drivers::mysql::Mysql::connect_url(&url)).unwrap()),
        };
        for save in [false, true] {
            let session = connect().with_timeout(Some(LIMIT));
            let running = std::thread::spawn({
                let (session, slow) = (session.clone(), slow.to_string());
                move || if save { RT.block_on(session.apply(vec![slow])) } else { run(&session, &slow).map(drop) }
            });
            std::thread::sleep(LIMIT / 2);
            frozen.store(true, Ordering::Relaxed);
            let error = running.join().unwrap().unwrap_err();
            assert!(error.contains("may or may not have taken effect"), "{error}");
            assert!(session.is_closed());
            assert!(run(&session, "select 1").is_err(), "it doesn't wait for an answer");
            frozen.store(false, Ordering::Relaxed);
            let again = RT.block_on(session.fork()).unwrap();
            assert_eq!(run(&again, "select 1").unwrap().rows(), 1);
        }
        proxy.abort();
    }
}
