//! A running query: its event stream, cancel, and the sink drivers fill it from.

use std::sync::atomic::{AtomicBool, Ordering};
use std::pin::pin;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::{Notify, OwnedMutexGuard};
use tokio::task::JoinHandle;

use crate::result::{Chunk, Event, ResultSet};
use crate::timeout::{Clock, Late};
use crate::transaction::CANCELED;
use crate::{Receiver, Sender};

const CHUNK_ROWS: usize = 4096;
/// Flush a partial chunk after this long, so slow queries still show rows early.
const FLUSH_EVERY: Duration = Duration::from_millis(30);

/// One tokio runtime for all database I/O. GPUI runs its own executor, so
/// tokio lives on its own threads and results cross over through channels.
pub(crate) static RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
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
    pub(crate) stopper: Stopper,
    /// Keeps the session open while its rows are wanted.
    pub(crate) _owner: Option<Arc<Owner>>,
}

/// Stops one operation on a session, and nothing else there.
pub struct Stopper {
    pub(crate) turn: Arc<Turn>,
    pub(crate) interrupt: Arc<Interrupt>,
}

impl Stopper {
    pub(crate) fn new(interrupt: Arc<Interrupt>) -> Self {
        Self { turn: Arc::default(), interrupt }
    }

    /// Interrupts it, or gives up its place if it's still waiting for its turn.
    pub fn cancel(&self) {
        self.turn.stop();
        self.turn.interrupt(&self.interrupt);
        self.turn.clock.cancel();
    }
}

/// What a session's clones and its unread queries share. Once the last is gone,
/// as when its tab closes, nothing more is sent, and what's still running is
/// interrupted and its connection closed, which rolls back an open transaction.
/// The threads doing the work must not hold one.
pub(crate) struct Owner {
    gone: Arc<AtomicBool>,
    abandon: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Owner {
    /// `abandon` ends whatever the connection is running, if anything.
    pub(crate) fn new(gone: Arc<AtomicBool>, abandon: impl FnOnce() + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { gone, abandon: Some(Box::new(abandon)) })
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // First, so that work starting now either sees this or gets interrupted.
        self.gone.store(true, Ordering::SeqCst);
        if let Some(abandon) = self.abandon.take() {
            abandon();
        }
    }
}

pub(crate) enum Interrupt {
    None,
    Pg(Box<crate::drivers::pg::Canceler>),
    Sqlite(Arc<OnceLock<rusqlite::InterruptHandle>>),
    Mysql(mysql_async::Opts, u32),
}

impl Interrupt {
    /// Stops what the connection is running. The task, if any, ends once the
    /// server has been told.
    fn send(&self) -> Option<JoinHandle<()>> {
        match self {
            Interrupt::None => None,
            Interrupt::Pg(canceler) => Some(canceler.cancel()),
            Interrupt::Sqlite(handle) => {
                if let Some(handle) = handle.get() {
                    handle.interrupt();
                }
                None
            }
            Interrupt::Mysql(opts, id) => Some(crate::drivers::mysql::cancel(opts.clone(), *id)),
        }
    }

    /// SQLite always answers.
    pub(crate) fn can_give_up(&self) -> bool {
        !matches!(self, Interrupt::Sqlite(_))
    }

    /// Waits while the database says it's still busy with what the connection ran,
    /// as MySQL can be for minutes undoing a stopped write. Closing the connection
    /// then would lose the open transaction for nothing. Postgres isn't asked: it
    /// undoes at once, and a cancel fails the transaction there anyway.
    pub(crate) async fn finished(&self) {
        if let Interrupt::Mysql(opts, id) = self {
            while crate::drivers::mysql::is_busy(opts, *id).await {
                tokio::time::sleep(ASK_AGAIN).await;
            }
        }
    }

    /// Closes a connection that doesn't answer. MySQL's is closed by the run,
    /// which has it.
    ///
    /// Only for one that [can be given up on](Self::can_give_up).
    pub(crate) fn give_up(&self) {
        if let Interrupt::Pg(canceler) = self {
            canceler.disconnect();
        }
    }
}

/// A query's turn on its connection, which does one thing at a time. An
/// interrupt stops whatever the connection is running, so it's only sent
/// during the turn, and the turn lasts until it has arrived.
#[derive(Default)]
pub(crate) struct Turn {
    stop: AtomicBool,
    stage: Mutex<Stage>,
    /// Told when a query gives up its place in the queue.
    left: Notify,
    pub(crate) clock: Clock,
}

#[derive(Default)]
enum Stage {
    #[default]
    Waiting,
    /// With the interrupt sent, if one was.
    Running(Option<JoinHandle<()>>),
    Over,
}

/// How often a database that's still busy after a cancel is asked again.
const ASK_AGAIN: Duration = Duration::from_secs(10);
/// How long a turn waits for its interrupt to arrive, on a network that hangs.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);

impl Turn {
    /// Waits for `connection`; None if stopped before that. Then call [`Turn::start`].
    pub(crate) async fn wait<T>(&self, connection: &Arc<tokio::sync::Mutex<T>>) -> Option<OwnedMutexGuard<T>> {
        use futures_util::future::{Either, select};
        match select(pin!(self.left.notified()), pin!(connection.clone().lock_owned())).await {
            Either::Left(_) => None,
            Either::Right((held, _)) => Some(held),
        }
    }

    /// From here on a cancel interrupts the connection. False if stopped already.
    pub(crate) fn start(&self) -> bool {
        let mut stage = self.stage();
        if !self.stopped() {
            *stage = Stage::Running(None);
        }
        !self.stopped()
    }

    /// Call before letting go of the connection: from here on a cancel does nothing.
    pub(crate) async fn end(&self) {
        self.end_within(INTERRUPT_TIMEOUT).await;
    }

    async fn end_within(&self, timeout: Duration) {
        let stage = std::mem::replace(&mut *self.stage(), Stage::Over);
        if let Stage::Running(Some(mut sent)) = stage
            && tokio::time::timeout(timeout, &mut sent).await.is_err()
        {
            // Left alone it could still arrive, and stop whatever runs next.
            sent.abort();
            let _ = sent.await;
        }
    }

    /// Stops reading rows, or waiting for the turn.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if matches!(*self.stage(), Stage::Waiting) {
            self.left.notify_one();
        }
    }

    pub(crate) fn interrupt(&self, interrupt: &Interrupt) {
        if let Stage::Running(sent) = &mut *self.stage()
            && sent.as_ref().is_none_or(|s| s.is_finished())
        {
            *sent = interrupt.send();
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// What to say of work on this turn that failed with `error`. `interrupted`:
    /// the database says it was told to stop.
    pub(crate) fn failure(&self, error: String, interrupted: bool) -> String {
        match self.clock.late(interrupted) {
            // Whether or not it was canceled, nobody knows what it did.
            Some(late @ Late::GivenUp(_)) => late.to_string(),
            _ if self.stopped() => CANCELED.into(),
            Some(late) => late.to_string(),
            None => error,
        }
    }

    fn stage(&self) -> MutexGuard<'_, Stage> {
        self.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Query {
    /// A query refused before running.
    pub(crate) fn refused(message: String) -> Self {
        let (sink, events, turn) = Sink::new();
        sink.finish(Err(message), None, None);
        Self { events, stopper: Stopper { turn, interrupt: Arc::new(Interrupt::None) }, _owner: None }
    }

    /// Stops the query: on the server too, not just the stream we read.
    pub fn cancel(&self) {
        self.stopper.cancel();
    }

    /// Drops the rows still to come, letting the database finish: it ends as
    /// canceled. Interrupting a query fails the transaction around it in
    /// Postgres; this keeps it. [`Query::cancel`] still works after it, for a
    /// database that takes too long.
    pub fn skip_rest(&self) {
        self.stopper.turn.stop();
    }

    /// Stops the clock of the session's time limit while nobody reads the rows,
    /// and starts it again.
    pub fn hold(&self, held: bool) {
        self.stopper.turn.clock.hold(held);
    }
}

/// Batches rows into chunks and ships them to the UI.
pub(crate) struct Sink {
    tx: Sender<Event>,
    turn: Arc<Turn>,
    pub(crate) chunk: Chunk,
    last_flush: Instant,
    started: Instant,
    /// The database says the run failed because it was told to stop.
    pub(crate) interrupted: bool,
    /// The time limit passed before the person's SQL was sent.
    unsent: bool,
    /// The run stopped short of its end, without an error from the database.
    cut: bool,
}

impl Sink {
    pub(crate) fn new() -> (Self, Receiver<Event>, Arc<Turn>) {
        // Bounded so a fast producer can't outrun the UI by more than a few chunks.
        let (tx, rx) = async_channel::bounded(8);
        let turn = Arc::<Turn>::default();
        let now = Instant::now();
        let sink = Self { tx, turn: turn.clone(), chunk: Chunk::default(), last_flush: now, started: now, interrupted: false, unsent: false, cut: false };
        (sink, rx, turn)
    }

    /// Waits for the query's turn on `connection`. None if by then it was
    /// stopped, or nobody is left to read it: it must not be sent.
    pub(crate) async fn wait<T>(&mut self, connection: &Arc<tokio::sync::Mutex<T>>, gone: &AtomicBool) -> Option<OwnedMutexGuard<T>> {
        let held = self.turn.wait(connection).await;
        let wanted = !self.tx.is_closed() && !gone.load(Ordering::SeqCst);
        let held = held.filter(|_| wanted && self.turn.start());
        self.cut = held.is_none();
        held
    }

    /// Whether not to send the person's SQL after all, once a driver has done
    /// what comes before it: then finish the run without it.
    pub(crate) fn too_late(&mut self, gone: &AtomicBool) -> bool {
        self.unsent = self.turn.clock.late(true).is_some();
        self.cut = self.unsent || self.unwanted() || gone.load(Ordering::SeqCst);
        self.cut
    }

    /// Returns false once canceled or the receiver is gone, so the producer stops.
    /// `types`: what the database calls each column's, where it says.
    pub(crate) fn columns(&mut self, names: Vec<String>, masked: Vec<bool>, types: Vec<Option<String>>) -> bool {
        self.flush();
        self.chunk = Chunk::new(names.len());
        self.cut = !self.send(Event::Columns(ResultSet::new(names, masked).with_types(types))) || self.stopped();
        !self.cut
    }

    /// Call after each full row.
    pub(crate) fn row_done(&mut self) -> bool {
        let n = self.chunk.rows();
        if n >= CHUNK_ROWS || self.last_flush.elapsed() >= FLUSH_EVERY {
            self.cut = !self.flush() || self.stopped();
            return !self.cut;
        }
        true
    }

    /// Canceled. Look right before sending a statement too: the server ignores
    /// a cancel that comes before it.
    pub(crate) fn stopped(&self) -> bool {
        self.turn.stopped()
    }

    /// Whether to leave out the statements still to come.
    pub(crate) fn skips_rest(&mut self) -> bool {
        self.cut = self.unwanted();
        self.cut
    }

    /// Nobody wants the rows still to come.
    pub(crate) fn unwanted(&self) -> bool {
        self.stopped() || self.tx.is_closed()
    }

    fn flush(&mut self) -> bool {
        self.last_flush = Instant::now();
        if self.chunk.rows() == 0 {
            return true;
        }
        let rows = self.chunk.take();
        self.send(Event::Rows(rows))
    }

    /// Waits for room if the reader is behind, which isn't the database's time.
    fn send(&self, event: Event) -> bool {
        match self.tx.try_send(event) {
            Ok(()) => true,
            Err(async_channel::TrySendError::Closed(_)) => false,
            Err(async_channel::TrySendError::Full(event)) => {
                self.turn.clock.sending(true);
                let sent = self.tx.send_blocking(event).is_ok();
                self.turn.clock.sending(false);
                sent
            }
        }
    }

    pub(crate) fn finish(mut self, result: Result<u64, String>, at: Option<usize>, code: Option<String>) {
        self.flush();
        let ev = match result {
            // Whether or not it was canceled, nobody knows what it did.
            Err(_) if let Some(late @ Late::GivenUp(_)) = self.turn.clock.late(false) => Event::Error { message: late.to_string(), at: None, code: None },
            // A cancel that came too late: what it did stays done, so say so.
            Ok(rows) if self.stopped() && !self.cut => Event::Done { rows, elapsed: self.started.elapsed() },
            _ if self.stopped() => Event::Canceled,
            Ok(_) if self.unsent && let Some(Late::Stopped(after)) = self.turn.clock.late(true) => Event::TimedOut { after },
            Ok(rows) => Event::Done { rows, elapsed: self.started.elapsed() },
            Err(_) if let Some(Late::Stopped(after)) = self.turn.clock.late(self.interrupted) => Event::TimedOut { after },
            Err(message) => Event::Error { message, at, code },
        };
        let _ = self.tx.send_blocking(ev);
    }
}

/// Generated data, for measuring the grid without a database.
pub fn synthetic(rows: usize, cols: usize) -> Query {
    let (mut sink, events, turn) = Sink::new();
    thread::spawn(move || {
        if !sink.columns((0..cols).map(|c| format!("col_{c}")).collect(), vec![], vec![]) {
            return sink.finish(Ok(0), None, None);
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
                return sink.finish(Ok(r as u64 + 1), None, None);
            }
        }
        sink.finish(Ok(rows as u64), None, None);
    });
    Query { events, stopper: Stopper { turn, interrupt: Arc::new(Interrupt::None) }, _owner: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_run_cut_short_is_canceled() {
        let ends = |run: fn(&mut Sink) -> Result<u64, String>| {
            let (mut sink, events, turn) = Sink::new();
            let stopper = Stopper { turn, interrupt: Arc::new(Interrupt::None) };
            stopper.cancel();
            let result = run(&mut sink);
            sink.finish(result, None, None);
            std::iter::from_fn(|| events.recv_blocking().ok()).last()
        };
        // It would be run again, and write twice.
        assert!(matches!(ends(|_| Ok(3)), Some(Event::Done { rows: 3, .. })), "it had finished");
        assert!(matches!(ends(|_| Err("interrupted".into())), Some(Event::Canceled)));
        assert!(matches!(ends(|sink| Ok(sink.too_late(&AtomicBool::new(false)).into())), Some(Event::Canceled)), "never sent");
        assert!(matches!(ends(|sink| Ok(sink.skips_rest().into())), Some(Event::Canceled)), "statements left out");
        assert!(matches!(ends(|sink| Ok(sink.columns(vec!["a".into()], vec![], vec![]).into())), Some(Event::Canceled)), "rows left out");
    }

    #[test]
    fn a_late_interrupt_is_never_sent() {
        let turn = Turn::default();
        let sent = Arc::new(AtomicBool::new(false));
        let late = sent.clone();
        RT.block_on(async {
            assert!(turn.start());
            // Its own connection takes longer than the turn waits.
            *turn.stage() = Stage::Running(Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                late.store(true, Ordering::Relaxed);
            })));
            turn.end_within(Duration::from_millis(50)).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        });
        assert!(!sent.load(Ordering::Relaxed), "it would stop the next query");
    }
}
