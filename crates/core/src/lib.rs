//! Query execution and result storage. No UI here, so the app, benches and a
//! future MCP server can all share it.

use std::fmt::Write as _;
use std::thread;
use std::time::{Duration, Instant};

pub use async_channel::{Receiver, Sender};

const NULL: u32 = 1 << 31;
const CHUNK_ROWS: usize = 4096;
/// Flush a partial chunk after this long, so slow queries still show rows early.
const FLUSH_EVERY: Duration = Duration::from_millis(30);

/// A block of rows. All cell text lives in one `String`; `ends[i]` is where
/// cell `i` (row-major) ends, with the top bit marking NULL. No per-cell heap
/// allocation.
#[derive(Default)]
pub struct Chunk {
    cols: usize,
    text: String,
    ends: Vec<u32>,
}

impl Chunk {
    fn new(cols: usize) -> Self {
        Self { cols, ..Default::default() }
    }

    pub fn rows(&self) -> usize {
        if self.cols == 0 { 0 } else { self.ends.len() / self.cols }
    }

    pub fn push(&mut self, v: Option<&str>) {
        match v {
            Some(s) => {
                self.text.push_str(s);
                self.end(0)
            }
            None => self.end(NULL),
        }
    }

    fn push_fmt(&mut self, v: impl std::fmt::Display) {
        let _ = write!(self.text, "{v}");
        self.end(0)
    }

    fn end(&mut self, flag: u32) {
        // ponytail: u32 offsets cap a chunk at 2 GiB of text; flushing at
        // CHUNK_ROWS keeps us far below that unless cells are ~500 KB each.
        self.ends.push(self.text.len() as u32 | flag);
    }

    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        let i = row * self.cols + col;
        let end = self.ends[i];
        if end & NULL != 0 {
            return None;
        }
        let start = if i == 0 { 0 } else { self.ends[i - 1] & !NULL };
        Some(&self.text[start as usize..end as usize])
    }

    pub fn heap_bytes(&self) -> usize {
        self.text.capacity() + self.ends.capacity() * 4
    }
}

/// A query result, filled chunk by chunk while the query streams.
#[derive(Default)]
pub struct ResultSet {
    pub columns: Vec<String>,
    chunks: Vec<Chunk>,
    /// First row index of each chunk, for binary search.
    starts: Vec<usize>,
    rows: usize,
}

impl ResultSet {
    pub fn new(columns: Vec<String>) -> Self {
        Self { columns, ..Default::default() }
    }

    pub fn append(&mut self, chunk: Chunk) {
        self.starts.push(self.rows);
        self.rows += chunk.rows();
        self.chunks.push(chunk);
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        let c = self.starts.partition_point(|&s| s <= row) - 1;
        self.chunks[c].get(row - self.starts[c], col)
    }

    pub fn heap_bytes(&self) -> usize {
        self.chunks.iter().map(Chunk::heap_bytes).sum()
    }
}

pub enum Event {
    /// A new result begins. Later `Rows` belong to it.
    Columns(Vec<String>),
    Rows(Chunk),
    Done { rows: u64, elapsed: Duration },
    Error(String),
}

/// Batches rows into chunks and ships them to the UI.
struct Sink {
    tx: Sender<Event>,
    chunk: Chunk,
    last_flush: Instant,
}

impl Sink {
    fn new(tx: Sender<Event>) -> Self {
        Self { tx, chunk: Chunk::default(), last_flush: Instant::now() }
    }

    /// Returns false once the receiver is gone, so the producer can stop.
    fn columns(&mut self, cols: Vec<String>) -> bool {
        self.flush();
        self.chunk = Chunk::new(cols.len());
        self.tx.send_blocking(Event::Columns(cols)).is_ok()
    }

    /// Call after each full row.
    fn row_done(&mut self) -> bool {
        let n = self.chunk.rows();
        if n >= CHUNK_ROWS || self.last_flush.elapsed() >= FLUSH_EVERY {
            return self.flush();
        }
        true
    }

    fn flush(&mut self) -> bool {
        self.last_flush = Instant::now();
        if self.chunk.rows() == 0 {
            return true;
        }
        let cols = self.chunk.cols;
        let mut full = std::mem::replace(&mut self.chunk, Chunk::new(cols));
        // Next chunk is likely the same size: reserve once, and drop growth slack
        // from the full one (otherwise up to 2x memory).
        self.chunk.text.reserve(full.text.len());
        self.chunk.ends.reserve(full.ends.len());
        full.text.shrink_to_fit();
        full.ends.shrink_to_fit();
        self.tx.send_blocking(Event::Rows(full)).is_ok()
    }

    fn finish(mut self, result: Result<u64, String>, started: Instant) {
        self.flush();
        let _ = self.tx.send_blocking(match result {
            Ok(rows) => Event::Done { rows, elapsed: started.elapsed() },
            Err(e) => Event::Error(e),
        });
    }
}

/// Bounded so a fast producer can't outrun the UI by more than a few chunks.
fn channel() -> (Sender<Event>, Receiver<Event>) {
    async_channel::bounded(8)
}

/// Generated data, for measuring the grid without a database.
pub fn synthetic(rows: usize, cols: usize) -> Receiver<Event> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let started = Instant::now();
        let mut sink = Sink::new(tx);
        sink.columns((0..cols).map(|c| format!("col_{c}")).collect());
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
                return;
            }
        }
        sink.finish(Ok(rows as u64), started);
    });
    rx
}

/// Streams a query over the simple (text) protocol: cells arrive as text,
/// ready to display, with no per-type decoding.
pub fn postgres(url: String, sql: String) -> Receiver<Event> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let started = Instant::now();
        let mut sink = Sink::new(tx);
        // ponytail: a runtime per query and NoTls; move to one shared runtime
        // with pooled connections and rustls in Phase 1.
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let result = rt.block_on(async {
            use futures_util::StreamExt;
            use tokio_postgres::SimpleQueryMessage::*;
            let (client, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
                .await
                .map_err(|e| e.to_string())?;
            tokio::spawn(conn);
            let stream = client.simple_query_raw(&sql).await.map_err(|e| e.to_string())?;
            futures_util::pin_mut!(stream);
            let mut rows = 0u64;
            while let Some(msg) = stream.next().await {
                match msg.map_err(|e| e.to_string())? {
                    RowDescription(cols) => {
                        if !sink.columns(cols.iter().map(|c| c.name().to_owned()).collect()) {
                            break;
                        }
                    }
                    Row(row) => {
                        for i in 0..row.len() {
                            sink.chunk.push(row.get(i));
                        }
                        rows += 1;
                        if !sink.row_done() {
                            break;
                        }
                    }
                    CommandComplete(_) | _ => {}
                }
            }
            Ok(rows)
        });
        sink.finish(result, started);
    });
    rx
}

pub fn sqlite(path: String, sql: String) -> Receiver<Event> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let started = Instant::now();
        let mut sink = Sink::new(tx);
        let result = (|| -> rusqlite::Result<u64> {
            use rusqlite::types::ValueRef::*;
            let conn = rusqlite::Connection::open(&path)?;
            let mut stmt = conn.prepare(&sql)?;
            let n = stmt.column_count();
            if !sink.columns(stmt.column_names().into_iter().map(String::from).collect()) {
                return Ok(0);
            }
            let mut rows = stmt.query([])?;
            let mut count = 0u64;
            while let Some(row) = rows.next()? {
                for i in 0..n {
                    match row.get_ref(i)? {
                        Null => sink.chunk.push(None),
                        Integer(v) => sink.chunk.push_fmt(v),
                        Real(v) => sink.chunk.push_fmt(v),
                        Text(t) => sink.chunk.push(Some(&String::from_utf8_lossy(t))),
                        Blob(b) => sink.chunk.push_fmt(format_args!("<blob {} bytes>", b.len())),
                    }
                }
                count += 1;
                if !sink.row_done() {
                    break;
                }
            }
            Ok(count)
        })();
        sink.finish(result.map_err(|e| e.to_string()), started);
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(rx: Receiver<Event>) -> ResultSet {
        let mut rs = ResultSet::default();
        while let Ok(ev) = rx.recv_blocking() {
            match ev {
                Event::Columns(c) => rs = ResultSet::new(c),
                Event::Rows(chunk) => rs.append(chunk),
                Event::Done { .. } => break,
                Event::Error(e) => panic!("{e}"),
            }
        }
        rs
    }

    #[test]
    fn chunk_roundtrip() {
        let mut c = Chunk::new(2);
        for v in [Some("a"), None, Some(""), Some("dé")] {
            c.push(v);
        }
        assert_eq!(c.rows(), 2);
        assert_eq!([c.get(0, 0), c.get(0, 1), c.get(1, 0), c.get(1, 1)], [Some("a"), None, Some(""), Some("dé")]);
    }

    #[test]
    fn synthetic_spans_chunks() {
        let rs = collect(synthetic(10_000, 4));
        assert_eq!(rs.rows(), 10_000);
        assert_eq!(rs.get(9_999, 0), Some("9999"));
        assert_eq!(rs.get(7_000, 2), None); // 7000 % 7 == 0
    }

    #[test]
    fn sqlite_types() {
        let sql = "select 1 as i, 2.5 as f, 'x' as t, null as n, x'0102' as b union all select 2, 0, '', null, null";
        let rs = collect(sqlite(":memory:".into(), sql.into()));
        assert_eq!(rs.columns, ["i", "f", "t", "n", "b"]);
        assert_eq!((0..5).map(|c| rs.get(0, c)).collect::<Vec<_>>(), [Some("1"), Some("2.5"), Some("x"), None, Some("<blob 2 bytes>")]);
        assert_eq!(rs.get(1, 2), Some(""));
    }
}
