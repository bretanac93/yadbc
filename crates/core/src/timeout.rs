//! A limit on how long a run waits for the database. Time a person spends on a
//! paused result doesn't count, nor does waiting for the session's turn.

use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::query::{Interrupt, RT, Turn};

/// How often a run that's over its limit is told to stop: an interrupt that
/// comes between two statements stops neither.
const AGAIN: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 1000 });
/// How many times, before the connection is given up on. Longer than reading the
/// masked tables again takes, which a canceled run waits for.
const TRIES: u32 = if cfg!(test) { 15 } else { 30 };

/// How long one address of a server may take to accept a connection: enough for
/// several lost packets on a slow VPN.
pub(crate) const REACH_WITHIN: Duration = Duration::from_secs(15);
/// How long a connection may be silent before the server's computer is asked if
/// it's still there. It answers by itself, however long a query takes, and the
/// question also keeps NATs and firewalls from forgetting the connection.
pub(crate) const PROBE_AFTER: Duration = Duration::from_secs(30);
/// How long that computer may leave data or questions unanswered before the
/// connection is dead. Long enough for a VPN or Wi-Fi to come back, since an
/// open transaction is lost with it. It never cuts off a running query, only one
/// too big for the network's buffers that nobody reads for that long: Postgres
/// reads it all first, but a pooler without a free connection may not.
pub(crate) const DEAD_AFTER: Duration = Duration::from_secs(60);

/// The time a run has waited for the database.
#[derive(Default)]
pub(crate) struct Clock {
    time: Mutex<Time>,
    given_up: Notify,
    canceled: Notify,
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
    /// The person stopped it, which has to reach the database too.
    canceled: bool,
    late: Option<Late>,
}

/// A run that had to be stopped, by its limit or a cancel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Late {
    /// It went over its limit, and the database was told to stop it.
    Stopped(Duration),
    /// The database didn't stop it, or didn't answer after it, and the connection
    /// was closed. With the limit, if that was why.
    GivenUp(Option<Duration>),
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

    /// Told by a cancel. One that doesn't get through is repeated.
    pub(crate) fn cancel(&self) {
        self.time().canceled = true;
        self.canceled.notify_one();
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

    /// Waits for `work`, which undoes a run or asks what it left. None if the
    /// database doesn't answer: then close the connection. Without a limit on
    /// runs there's none here either, until the person cancels.
    pub(crate) async fn clean_up<T>(&self, limit: Option<Duration>, interrupt: &Interrupt, work: impl Future<Output = T>) -> Option<T> {
        use futures_util::future::{Either, select};
        let too_long = async {
            if limit.is_none() {
                while !self.time().canceled {
                    self.canceled.notified().await;
                }
            }
            tokio::time::sleep(AGAIN * TRIES).await;
            if limit.is_none() {
                interrupt.finished().await;
            }
        };
        let result = match select(pin!(work), pin!(too_long)).await {
            Either::Left((result, _)) => Some(result),
            Either::Right(_) => None,
        };
        if result.is_none() {
            let mut time = self.time();
            time.late = Some(match time.late {
                Some(Late::Stopped(limit)) => Late::GivenUp(Some(limit)),
                _ => Late::GivenUp(None),
            });
        }
        result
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
            Late::GivenUp(limit) => {
                if let Some(limit) = limit {
                    write!(f, "{} ", Late::Stopped(*limit))?;
                }
                f.write_str("Database unresponsive. Connection closed. Changes may have taken effect.")
            }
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
/// it has waited for `limit`, or was canceled: if the database doesn't stop,
/// its connection is closed. Without a limit, a canceled run that the database
/// says it's still undoing gets the time it needs.
pub(crate) fn watch(turn: &Arc<Turn>, interrupt: &Arc<Interrupt>, limit: Option<Duration>) -> Watch {
    let (turn, interrupt) = (turn.clone(), interrupt.clone());
    turn.clock.time().since = Some(Instant::now());
    Watch(RT.spawn(async move {
        let canceled = loop {
            let (left, runs, canceled) = {
                let time = turn.clock.time();
                (limit.map_or(Duration::MAX, |limit| limit.saturating_sub(time.used(Instant::now()))), time.runs(), time.canceled)
            };
            let wait = match left.is_zero() {
                _ if canceled => break true,
                // Nobody wants its rows, but it's left to finish because stopping
                // it could end its transaction: see `Query::skip_rest`.
                true if turn.stopped() => Duration::from_secs(60),
                true => break false,
                false if runs => left,
                // Stopped clocks are looked at again now and then.
                false => left.max(Duration::from_millis(100)),
            };
            let _ = tokio::time::timeout(wait, turn.clock.canceled.notified()).await;
        };
        let limit_passed = limit.filter(|_| !canceled);
        if let Some(limit) = limit_passed {
            turn.clock.time().late = Some(Late::Stopped(limit));
        }
        for tries in 1.. {
            stop(&turn, &interrupt);
            tokio::time::sleep(AGAIN).await;
            if tries >= TRIES && interrupt.can_give_up() {
                break;
            }
        }
        if limit.is_none() {
            interrupt.finished().await;
        }
        turn.clock.time().late = Some(Late::GivenUp(limit_passed));
        interrupt.give_up();
        turn.clock.given_up.notify_one();
    }))
}

/// Stops a late run the way a cancel does. It isn't marked as canceled, so the
/// database's answer says whether it was stopped or had just finished.
fn stop(turn: &Turn, interrupt: &Interrupt) {
    turn.interrupt(interrupt);
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

    /// A run that nothing answers: `during` gets its turn, and the end is why it
    /// was given up on, or None if it wasn't within `wait`.
    fn unanswered(limit: Option<Duration>, wait: Duration, during: impl FnOnce(&Turn)) -> Option<Late> {
        RT.block_on(async {
            let turn = Arc::<Turn>::default();
            let _held = turn.wait(&Arc::new(tokio::sync::Mutex::new(()))).await.unwrap();
            let _watch = watch(&turn, &Arc::new(Interrupt::None), limit);
            during(&turn);
            let run = turn.clock.unless_given_up(std::future::pending::<()>());
            tokio::time::timeout(wait, run).await.ok().and_then(|_| turn.clock.late(false))
        })
    }

    #[test]
    fn a_cancel_that_gets_nowhere_ends_too() {
        let (long, soon) = (Some(Duration::from_secs(600)), Some(Duration::from_millis(100)));
        let (short, enough) = (Duration::from_millis(500), AGAIN * (TRIES + 2));
        let cancel = |turn: &Turn| {
            turn.stop();
            turn.clock.cancel();
        };
        let later = |turn: &Turn| {
            turn.stop();
            std::thread::sleep(short);
            turn.clock.cancel();
        };
        std::thread::scope(|s| {
            s.spawn(|| assert_eq!(unanswered(long, enough, cancel), Some(Late::GivenUp(None)), "without waiting for the limit"));
            s.spawn(|| assert_eq!(unanswered(None, enough, cancel), Some(Late::GivenUp(None)), "without a limit too"));
            s.spawn(|| assert_eq!(unanswered(None, enough, |_| {}), None, "nobody asked for it to end"));
            s.spawn(|| assert_eq!(unanswered(None, enough, Turn::stop), None, "nor here"));
            s.spawn(|| assert_eq!(unanswered(soon, enough, |_| {}), Some(Late::GivenUp(soon))));
            // Left to finish on purpose, until it's canceled after all.
            s.spawn(|| assert_eq!(unanswered(soon, enough, Turn::stop), None));
            s.spawn(|| assert_eq!(unanswered(soon, enough, later), Some(Late::GivenUp(None))));
        });
        assert!(!Late::GivenUp(None).to_string().contains("Timed out"));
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
        // Approved SQL runs read-only, in a session of its own.
        let approved = session.clone().with_timeout(Some(LIMIT)).query_read_only(slow);
        assert_eq!(RT.block_on(collect(approved)).err().as_deref(), Some(LATE));
        drop(session);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// SQLite sleeps until another connection's lock is gone, deaf to interrupts.
    #[test]
    fn sqlite_times_out_waiting_for_a_lock() {
        let path = std::env::temp_dir().join(format!("yadbc-locked-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("create table t (id integer primary key); begin immediate").unwrap();
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy())).with_timeout(Some(LIMIT));
        let insert = "insert into t values (1)";
        // Each on its own, against the 5 s it waits without a limit: SQLite counts the
        // sleeps it asked for, and a busy machine's take up to three times as long.
        let late = |work: &dyn Fn() -> Option<String>| {
            let started = Instant::now();
            assert_eq!(work().as_deref(), Some(LATE));
            assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        };
        let apply = || RT.block_on(session.apply(vec![insert.into()])).err();
        late(&|| run(&session, insert).err());
        late(&apply);
        // Saves join an open transaction, and it survives one that's late.
        RT.block_on(session.transact(TxCommand::Begin)).unwrap();
        late(&apply);
        assert_eq!(session.transaction().state, TxState::Open);
        RT.block_on(session.transact(TxCommand::Rollback)).unwrap();
        other.execute_batch("rollback").unwrap();
        RT.block_on(session.apply(vec![insert.into()])).unwrap();
        assert_eq!(run(&session, "select id from t").unwrap().rows(), 1);
        // The connection's own setting is back, or the user's.
        for (set, wait) in [("select 1", "5000"), ("pragma busy_timeout = 7000", "7000"), ("select 1", "7000")] {
            run(&session, set).unwrap();
            assert_eq!(run(&session.clone().with_timeout(None), "pragma busy_timeout").unwrap().get(0, 0), Some(wait), "{set}");
        }
        drop((session, other));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pg_timeouts() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        run(&session, "drop schema if exists yadbc_late cascade; create schema yadbc_late; create table yadbc_late.t (id int primary key)").unwrap();
        timeouts(&session, "yadbc_late.t", "select count(*) from pg_sleep(60)", "select 0 from pg_sleep(0.6)", "select generate_series(1, 1000000000000)");
        run(&session, "drop schema yadbc_late cascade").unwrap();
    }

    #[test]
    fn pg_gives_up() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        run(&session, "drop schema if exists yadbc_frozen cascade; create schema yadbc_frozen; create table yadbc_frozen.t (id int primary key)").unwrap();
        gives_up(&session, &url, "yadbc_frozen.t", "select pg_sleep(60)");
        run(&session, "drop schema yadbc_frozen cascade").unwrap();
    }

    #[test]
    fn pg_late_interrupts_miss() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        late_interrupts_miss(&session, &url, "select 0 from pg_sleep({S})");
    }

    /// `sleep` returns early instead of failing.
    const MYSQL_SLOW: &str = "select count(*) from information_schema.collations a, information_schema.collations b, information_schema.collations c, information_schema.collations d";

    #[test]
    fn mysql_timeouts() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        run(&session, "drop database if exists yadbc_late; create database yadbc_late; create table yadbc_late.t (id int primary key)").unwrap();
        let endless = "with recursive g(n) as (select 1 union all select n + 1 from g where n < 1000) select /*+ no_bnl() */ 1 from g a, g b, g c, g d";
        timeouts(&session, "yadbc_late.t", MYSQL_SLOW, "select sleep(0.6)", endless);
        run(&session, "drop database yadbc_late").unwrap();
    }

    #[test]
    fn mysql_gives_up() {
        let (Some(my), Ok(url)) = (crate::tests::mysql(), std::env::var("YADBC_TEST_MYSQL")) else { return };
        let session = Session::Mysql(my);
        run(&session, "drop database if exists yadbc_frozen; create database yadbc_frozen; create table yadbc_frozen.t (id int primary key)").unwrap();
        gives_up(&session, &url, "yadbc_frozen.t", MYSQL_SLOW);
        run(&session, "drop database yadbc_frozen").unwrap();
    }

    #[test]
    fn mysql_late_interrupts_miss() {
        let (Some(my), Ok(url)) = (crate::tests::mysql(), std::env::var("YADBC_TEST_MYSQL")) else { return };
        late_interrupts_miss(&Session::Mysql(my), &url, "select sleep({S})");
    }

    /// Carries connections to the server of a test URL, and can fail like a network.
    struct Proxy {
        url: String,
        /// Nothing gets through, though nothing closes either.
        frozen: Arc<AtomicBool>,
        /// New connections wait this many milliseconds.
        delay: Arc<AtomicU64>,
        /// It freezes by itself once a client sends this.
        freeze_at: Arc<Mutex<Option<&'static [u8]>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Proxy {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Proxy {
        fn to(url: &str) -> Self {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let (start, address) = url.split_once('@').unwrap();
            let (server, rest) = address.split_once('/').map_or((address, String::new()), |(s, r)| (s, format!("/{r}")));
            let server = server.to_string();
            let listener = RT.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
            let url = format!("{start}@{}{rest}", listener.local_addr().unwrap());
            let (frozen, delay) = (Arc::<AtomicBool>::default(), Arc::<AtomicU64>::default());
            let (is_frozen, delays) = (frozen.clone(), delay.clone());
            let freeze_at = Arc::<Mutex<Option<&'static [u8]>>>::default();
            let trigger = freeze_at.clone();
            let task = RT.spawn(async move {
                while let Ok((client, _)) = listener.accept().await {
                    let (server, frozen, trigger) = (server.clone(), is_frozen.clone(), trigger.clone());
                    let delay = Duration::from_millis(delays.load(Ordering::Relaxed));
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let (from_client, to_client) = client.into_split();
                        let (from_server, to_server) = tokio::net::TcpStream::connect(&server).await.unwrap().into_split();
                        for (mut from, mut to) in [(from_client, to_server), (from_server, to_client)] {
                            let (frozen, trigger) = (frozen.clone(), trigger.clone());
                            tokio::spawn(async move {
                                let mut buffer = [0; 4096];
                                while let Ok(n @ 1..) = from.read(&mut buffer).await {
                                    if trigger.lock().unwrap().is_some_and(|at| buffer[..n].windows(at.len()).any(|w| w == at)) {
                                        frozen.store(true, Ordering::Relaxed);
                                    }
                                    while frozen.load(Ordering::Relaxed) {
                                        tokio::time::sleep(Duration::from_millis(20)).await;
                                    }
                                    if to.write_all(&buffer[..n]).await.is_err() {
                                        break;
                                    }
                                }
                            });
                        }
                    });
                }
            });
            Self { url, frozen, delay, freeze_at, task }
        }

        fn connect(&self, like: &Session) -> Session {
            match like {
                Session::Pg(_) => Session::Pg(RT.block_on(crate::Pg::connect_url(&self.url)).unwrap()),
                // Or it goes around this, through the socket of a server on this computer.
                _ => Session::Mysql(RT.block_on(crate::Mysql::connect_url(&format!("{}?prefer_socket=false", self.url))).unwrap()),
            }
        }
    }

    /// A network that stops carrying anything, without closing: whatever runs
    /// then ends, says it doesn't know what happened, and leaves no locks behind.
    /// `t` is an empty table with a key `id`, and `slow` takes a minute, or fails
    /// if it's stopped.
    fn gives_up(direct: &Session, url: &str, t: &str, slow: &str) {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum During {
            Query,
            Canceled,
            /// Without a time limit.
            CanceledFree,
            Save,
            /// Before its savepoint.
            SaveStart,
            /// Once the save was stopped, before it's undone.
            Undo,
            /// Once the query was stopped, before MySQL says what became of the transaction.
            Check,
        }
        let mysql = matches!(direct, Session::Mysql(_));
        let all = [During::Query, During::Canceled, During::CanceledFree, During::Save, During::SaveStart, During::Undo, During::Check];
        let ends = &|id: usize, during: During| {
            let proxy = Proxy::to(url);
            // Only a cancel ends it before the limit.
            let limit = match during {
                During::Canceled => Some(Duration::from_secs(600)),
                During::CanceledFree => None,
                _ => Some(LIMIT),
            };
            let session = proxy.connect(direct).with_timeout(limit);
            run(&session, &format!("begin; insert into {t} (id) values ({id})")).unwrap();
            let freeze = || proxy.frozen.store(true, Ordering::Relaxed);
            *proxy.freeze_at.lock().unwrap() = match during {
                During::Undo => Some(b"rollback to"),
                // A ping.
                During::Check => Some(&[1, 0, 0, 0, 14]),
                _ => None,
            };
            let error = match during {
                During::Check => RT.block_on(collect(session.query(slow.into()))).err(),
                During::Undo => RT.block_on(session.apply(vec![slow.into()])).err(),
                During::Query | During::Canceled | During::CanceledFree => {
                    let query = session.query(slow.into());
                    std::thread::sleep(LIMIT / 2);
                    freeze();
                    if during != During::Query {
                        query.cancel();
                    }
                    RT.block_on(collect(query)).err()
                }
                During::Save | During::SaveStart => {
                    if during == During::SaveStart {
                        freeze();
                    }
                    let saving = std::thread::spawn({
                        let (session, slow) = (session.clone(), slow.to_string());
                        move || RT.block_on(session.apply(vec![slow]))
                    });
                    std::thread::sleep(LIMIT / 2);
                    freeze();
                    saving.join().unwrap().err()
                }
            };
            *proxy.freeze_at.lock().unwrap() = None;
            let error = error.unwrap();
            assert!(error.contains("Changes may have taken effect"), "{during:?}: {error}");
            assert_eq!((session.is_closed(), session.transaction().state), (true, TxState::Lost), "{during:?}");
            assert!(run(&session, "select 1").is_err(), "it doesn't wait for an answer");
            proxy.frozen.store(false, Ordering::Relaxed);
            let again = RT.block_on(session.with_timeout(None).fork()).unwrap();
            assert_eq!(run(&again, "select 1").unwrap().rows(), 1);
            if mysql {
                // The lost transaction had a lock on this key, and a minute to go.
                let other = RT.block_on(direct.fork()).unwrap().with_timeout(Some(Duration::from_secs(20)));
                run(&other, &format!("insert into {t} (id) values ({id}); delete from {t} where id = {id}")).unwrap_or_else(|e| panic!("{during:?}: {e}"));
            }
        };
        std::thread::scope(|s| {
            for (id, during) in all.into_iter().take(if mysql { 7 } else { 6 }).enumerate() {
                s.spawn(move || ends(id, during));
            }
        });
        if !mysql {
            // Postgres goes on with the statements, and their locks, until they're done.
            let holders = format!("select pid from pg_locks where relation = '{t}'::regclass and pid <> pg_backend_pid()");
            run(direct, &format!("select pg_terminate_backend(pid) from ({holders}) p")).unwrap();
        }
    }

    /// An interrupt that takes longer to arrive than the run it's for: the next
    /// query isn't stopped in its place. `sleep` waits {S} seconds and returns 0.
    fn late_interrupts_miss(direct: &Session, url: &str, sleep: &str) {
        let proxy = Proxy::to(url);
        let session = proxy.connect(direct);
        proxy.delay.store(7000, Ordering::Relaxed);
        let limited = session.clone().with_timeout(Some(LIMIT));
        let _ = run(&limited, &sleep.replace("{S}", "0.8"));
        assert_eq!(run(&session, &sleep.replace("{S}", "9")).unwrap().get(0, 0), Some("0"));
    }
}
