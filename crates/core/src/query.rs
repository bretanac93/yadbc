//! A running query: its event stream, cancel, and the sink drivers fill it from.

use std::sync::atomic::{AtomicBool, Ordering};
use std::pin::pin;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::{Notify, OwnedMutexGuard};
use tokio::task::JoinHandle;

use crate::result::{Chunk, Event};
use crate::timeout::{Clock, Late};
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
    pub(crate) turn: Arc<Turn>,
    pub(crate) interrupt: Arc<Interrupt>,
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

    pub(crate) fn can_give_up(&self) -> bool {
        !matches!(self, Interrupt::Sqlite(_))
    }

    /// Closes a connection that doesn't answer. MySQL's is closed by the run,
    /// which has it, but the server could go on with the statement, and keep its
    /// locks, long after. SQLite always answers.
    ///
    /// Only for one that [can be given up on](Self::can_give_up).
    pub(crate) fn give_up(&self) {
        match self {
            Interrupt::Pg(canceler) => canceler.disconnect(),
            Interrupt::Mysql(opts, id) => crate::drivers::mysql::kill(opts.clone(), *id),
            Interrupt::Sqlite(_) | Interrupt::None => {}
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

/// How long a turn waits for its interrupt to arrive, on a network that hangs.
const INTERRUPT_TIMEOUT: Duration = Duration::from_secs(5);

impl Turn {
    /// Waits for `connection`; None if the query was stopped before its turn.
    pub(crate) async fn wait<T>(&self, connection: &Arc<tokio::sync::Mutex<T>>) -> Option<OwnedMutexGuard<T>> {
        use futures_util::future::{Either, select};
        let held = match select(pin!(self.left.notified()), pin!(connection.clone().lock_owned())).await {
            Either::Left(_) => return None,
            Either::Right((held, _)) => held,
        };
        let mut stage = self.stage();
        if self.stopped() {
            return None;
        }
        *stage = Stage::Running(None);
        Some(held)
    }

    /// Call before letting go of the connection: from here on a cancel does nothing.
    pub(crate) async fn end(&self) {
        let stage = std::mem::replace(&mut *self.stage(), Stage::Over);
        if let Stage::Running(Some(sent)) = stage {
            let _ = tokio::time::timeout(INTERRUPT_TIMEOUT, sent).await;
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

    fn stage(&self) -> MutexGuard<'_, Stage> {
        self.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Query {
    /// Stops the query: on the server too, not just the stream we read.
    pub fn cancel(&self) {
        self.turn.stop();
        self.turn.interrupt(&self.interrupt);
        self.turn.clock.cancel();
    }

    /// Drops the rows still to come, letting the database finish: it ends as
    /// canceled. Interrupting a query fails the transaction around it in
    /// Postgres; this keeps it. [`Query::cancel`] still works after it, for a
    /// database that takes too long.
    pub fn skip_rest(&self) {
        self.turn.stop();
    }

    /// Stops the clock of the session's time limit while nobody reads the rows,
    /// and starts it again.
    pub fn hold(&self, held: bool) {
        self.turn.clock.hold(held);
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
}

impl Sink {
    pub(crate) fn new() -> (Self, Receiver<Event>, Arc<Turn>) {
        // Bounded so a fast producer can't outrun the UI by more than a few chunks.
        let (tx, rx) = async_channel::bounded(8);
        let turn = Arc::<Turn>::default();
        let now = Instant::now();
        let sink = Self { tx, turn: turn.clone(), chunk: Chunk::default(), last_flush: now, started: now, interrupted: false };
        (sink, rx, turn)
    }

    /// Returns false once canceled or the receiver is gone, so the producer stops.
    pub(crate) fn columns(&mut self, cols: Vec<String>) -> bool {
        self.flush();
        self.chunk = Chunk::new(cols.len());
        self.send(Event::Columns(cols)) && !self.stopped()
    }

    /// Call after each full row.
    pub(crate) fn row_done(&mut self) -> bool {
        let n = self.chunk.rows();
        if n >= CHUNK_ROWS || self.last_flush.elapsed() >= FLUSH_EVERY {
            return self.flush() && !self.stopped();
        }
        true
    }

    pub(crate) fn stopped(&self) -> bool {
        self.turn.stopped()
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

    pub(crate) fn finish(mut self, result: Result<u64, String>, at: Option<usize>) {
        self.flush();
        let ev = match result {
            // Whether or not it was canceled, nobody knows what it did.
            Err(_) if let Some(late @ Late::GivenUp(_)) = self.turn.clock.late(false) => Event::Error { message: late.to_string(), at: None },
            _ if self.stopped() => Event::Canceled,
            Ok(rows) => Event::Done { rows, elapsed: self.started.elapsed() },
            Err(_) if let Some(Late::Stopped(after)) = self.turn.clock.late(self.interrupted) => Event::TimedOut { after },
            Err(message) => Event::Error { message, at },
        };
        let _ = self.tx.send_blocking(ev);
    }
}

/// Generated data, for measuring the grid without a database.
pub fn synthetic(rows: usize, cols: usize) -> Query {
    let (mut sink, events, turn) = Sink::new();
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
    Query { events, turn, interrupt: Arc::new(Interrupt::None) }
}

