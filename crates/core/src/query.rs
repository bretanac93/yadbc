//! A running query: its event stream, cancel, and the sink drivers fill it from.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::result::{Chunk, Event, ResultSet};
use crate::tls::Tls;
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
    pub(crate) stop: Arc<AtomicBool>,
    pub(crate) interrupt: Interrupt,
}

pub(crate) enum Interrupt {
    None,
    Pg(tokio_postgres::CancelToken, Tls),
    Sqlite(rusqlite::InterruptHandle),
    Mysql(mysql_async::Opts, u32),
}

impl Query {
    /// A query refused before running.
    pub(crate) fn refused(message: String) -> Self {
        let (sink, events, stop) = Sink::new();
        sink.finish(Err(message), None);
        Self { events, stop, interrupt: Interrupt::None }
    }

    /// Stops the query: on the server too, not just the stream we read.
    pub fn cancel(&self) {
        // Producer gone: the query already finished. Sending a Postgres cancel
        // now could hit the next query on the same connection.
        if self.events.sender_count() == 0 {
            return;
        }
        self.stop.store(true, Ordering::Relaxed);
        match &self.interrupt {
            Interrupt::None => {}
            Interrupt::Pg(token, tls) => {
                let (token, tls) = (token.clone(), tls.clone());
                RT.spawn(async move {
                    let _ = token.cancel_query(tls).await;
                });
            }
            Interrupt::Sqlite(handle) => handle.interrupt(),
            Interrupt::Mysql(opts, id) => crate::drivers::mysql::cancel(opts.clone(), *id),
        }
    }
}

/// Batches rows into chunks and ships them to the UI.
pub(crate) struct Sink {
    tx: Sender<Event>,
    stop: Arc<AtomicBool>,
    pub(crate) chunk: Chunk,
    last_flush: Instant,
    started: Instant,
}

impl Sink {
    pub(crate) fn new() -> (Self, Receiver<Event>, Arc<AtomicBool>) {
        // Bounded so a fast producer can't outrun the UI by more than a few chunks.
        let (tx, rx) = async_channel::bounded(8);
        let stop = Arc::new(AtomicBool::new(false));
        let now = Instant::now();
        let sink = Self { tx, stop: stop.clone(), chunk: Chunk::default(), last_flush: now, started: now };
        (sink, rx, stop)
    }

    /// Returns false once canceled or the receiver is gone, so the producer stops.
    pub(crate) fn columns(&mut self, names: Vec<String>, masked: Vec<bool>) -> bool {
        self.flush();
        self.chunk = Chunk::new(names.len());
        self.tx.send_blocking(Event::Columns(ResultSet::new(names, masked))).is_ok() && !self.stopped()
    }

    /// Call after each full row.
    pub(crate) fn row_done(&mut self) -> bool {
        let n = self.chunk.rows();
        if n >= CHUNK_ROWS || self.last_flush.elapsed() >= FLUSH_EVERY {
            return self.flush() && !self.stopped();
        }
        true
    }

    /// Whether it was canceled: check after any work of ours, before sending the
    /// person's SQL, as the server only stops what is already running.
    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn flush(&mut self) -> bool {
        self.last_flush = Instant::now();
        if self.chunk.rows() == 0 {
            return true;
        }
        self.tx.send_blocking(Event::Rows(self.chunk.take())).is_ok()
    }

    pub(crate) fn finish(mut self, result: Result<u64, String>, at: Option<usize>) {
        self.flush();
        let ev = match result {
            _ if self.stopped() => Event::Canceled,
            Ok(rows) => Event::Done { rows, elapsed: self.started.elapsed() },
            Err(message) => Event::Error { message, at },
        };
        let _ = self.tx.send_blocking(ev);
    }
}

/// Generated data, for measuring the grid without a database.
pub fn synthetic(rows: usize, cols: usize) -> Query {
    let (mut sink, events, stop) = Sink::new();
    thread::spawn(move || {
        if !sink.columns((0..cols).map(|c| format!("col_{c}")).collect(), vec![]) {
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
    Query { events, stop, interrupt: Interrupt::None }
}

