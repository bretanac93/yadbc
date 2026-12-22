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
/// How many times, before the connection is given up on.
const TRIES: u32 = if cfg!(test) { 5 } else { 30 };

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
    /// The database didn't, and the connection was closed. With the limit, if
    /// that was why.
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
                f.write_str("The database didn't stop the run, so its connection was closed: it may or may not have taken effect.")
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
/// its connection is closed.
pub(crate) fn watch(turn: &Arc<Turn>, interrupt: &Arc<Interrupt>, limit: Option<Duration>) -> Option<Watch> {
    let limit = limit?;
    let (turn, interrupt) = (turn.clone(), interrupt.clone());
    turn.clock.time().since = Some(Instant::now());
    Some(Watch(RT.spawn(async move {
        let canceled = loop {
            let (left, runs, canceled) = {
                let time = turn.clock.time();
                (limit.saturating_sub(time.used(Instant::now())), time.runs(), time.canceled)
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
        if !canceled {
            turn.clock.time().late = Some(Late::Stopped(limit));
        }
        for tries in 1.. {
            stop(&turn, &interrupt);
            tokio::time::sleep(AGAIN).await;
            if tries >= TRIES && interrupt.can_give_up() {
                break;
            }
        }
        turn.clock.time().late = Some(Late::GivenUp((!canceled).then_some(limit)));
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
    fn unanswered(limit: Duration, wait: Duration, during: impl FnOnce(&Turn)) -> Option<Late> {
        RT.block_on(async {
            let turn = Arc::<Turn>::default();
            let _held = turn.wait(&Arc::new(tokio::sync::Mutex::new(()))).await.unwrap();
            let _watch = watch(&turn, &Arc::new(Interrupt::None), Some(limit));
            during(&turn);
            let run = turn.clock.unless_given_up(std::future::pending::<()>());
            tokio::time::timeout(wait, run).await.ok().and_then(|_| turn.clock.late(false))
        })
    }

    #[test]
    fn a_cancel_that_gets_nowhere_ends_too() {
        let (long, soon) = (Duration::from_secs(600), Duration::from_millis(100));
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
            s.spawn(|| assert_eq!(unanswered(soon, enough, |_| {}), Some(Late::GivenUp(Some(soon)))));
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
        drop(session);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pg_timeouts() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        run(&session, "drop schema if exists yadbc_late cascade; create schema yadbc_late; create table yadbc_late.t (id int primary key)").unwrap();
        timeouts(&session, "yadbc_late.t", "select count(*) from pg_sleep(60)", "select 0 from pg_sleep(0.6)", "select generate_series(1, 1000000000000)");
        gives_up(&session, &url, "yadbc_late.t", "select pg_sleep(60)");
        run(&session, "drop schema yadbc_late cascade").unwrap();
        late_interrupts_miss(&session, &url, "select 0 from pg_sleep({S})");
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
        let url = std::env::var("YADBC_TEST_MYSQL").unwrap();
        gives_up(&session, &url, "yadbc_late.t", "select sleep(60)");
        run(&session, "drop database yadbc_late").unwrap();
        late_interrupts_miss(&session, &url, "select sleep({S})");
    }

    /// Carries connections to the server of a test URL, and can fail like a network.
    struct Proxy {
        url: String,
        /// Nothing gets through, though nothing closes either.
        frozen: Arc<AtomicBool>,
        /// New connections wait this many milliseconds.
        delay: Arc<AtomicU64>,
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
            let task = RT.spawn(async move {
                while let Ok((client, _)) = listener.accept().await {
                    let (server, frozen) = (server.clone(), is_frozen.clone());
                    let delay = Duration::from_millis(delays.load(Ordering::Relaxed));
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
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
                    });
                }
            });
            Self { url, frozen, delay, task }
        }

        fn connect(&self, like: &Session) -> Session {
            match like {
                Session::Pg(_) => Session::Pg(RT.block_on(crate::Pg::connect_url(&self.url)).unwrap()),
                _ => Session::Mysql(RT.block_on(crate::Mysql::connect_url(&self.url)).unwrap()),
            }
        }
    }

    /// A network that stops carrying anything, without closing: whatever runs
    /// then ends, says it doesn't know what happened, and leaves no locks behind.
    /// `t` is an empty table with a key `id`, and `slow` takes a minute.
    fn gives_up(direct: &Session, url: &str, t: &str, slow: &str) {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum During {
            Query,
            Canceled,
            Save,
            /// Before its savepoint.
            SaveStart,
        }
        let proxy = Proxy::to(url);
        for during in [During::Query, During::Canceled, During::Save, During::SaveStart] {
            // Only a cancel ends it before the limit.
            let limit = if during == During::Canceled { Duration::from_secs(600) } else { LIMIT };
            let session = proxy.connect(direct).with_timeout(Some(limit));
            run(&session, &format!("begin; insert into {t} (id) values (1)")).unwrap();
            let freeze = || proxy.frozen.store(true, Ordering::Relaxed);
            let error = match during {
                During::Query | During::Canceled => {
                    let query = session.query(slow.into());
                    std::thread::sleep(LIMIT / 2);
                    freeze();
                    if during == During::Canceled {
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
            let error = error.unwrap();
            assert!(error.contains("may or may not have taken effect"), "{during:?}: {error}");
            assert_eq!((session.is_closed(), session.transaction().state), (true, TxState::Lost), "{during:?}");
            assert!(run(&session, "select 1").is_err(), "it doesn't wait for an answer");
            proxy.frozen.store(false, Ordering::Relaxed);
            let again = RT.block_on(session.with_timeout(None).fork()).unwrap();
            assert_eq!(run(&again, "select 1").unwrap().rows(), 1);
            if matches!(direct, Session::Mysql(_)) {
                // The lost transaction had a lock on this key, and a minute to go.
                let other = RT.block_on(direct.fork()).unwrap().with_timeout(Some(Duration::from_secs(20)));
                run(&other, &format!("insert into {t} (id) values (1); delete from {t} where id = 1")).unwrap_or_else(|e| panic!("{during:?}: {e}"));
            }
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
