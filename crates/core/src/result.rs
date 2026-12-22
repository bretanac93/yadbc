//! Query results as they stream in: rows in chunks, with one allocation for a chunk's text.

use std::fmt::Write as _;
use std::time::Duration;

const NULL: u32 = 1 << 31;

/// A block of rows. All cell text lives in one `String`; `ends[i]` is where
/// cell `i` (row-major) ends, with the top bit marking NULL. No per-cell heap
/// allocation.
#[derive(Clone, Default)]
pub struct Chunk {
    cols: usize,
    text: String,
    ends: Vec<u32>,
}

impl Chunk {
    pub fn new(cols: usize) -> Self {
        Self { cols, ..Default::default() }
    }

    pub fn rows(&self) -> usize {
        self.ends.len().checked_div(self.cols).unwrap_or(0)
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

    pub(crate) fn push_fmt(&mut self, v: impl std::fmt::Display) {
        let _ = write!(self.text, "{v}");
        self.end(0)
    }

    fn end(&mut self, flag: u32) {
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

    /// Hands over the rows so far and starts an empty chunk of the same shape.
    /// The next chunk is likely as big: reserve once, and drop growth slack
    /// from the full one (otherwise up to 2x memory).
    pub(crate) fn take(&mut self) -> Chunk {
        let mut full = std::mem::replace(self, Chunk::new(self.cols));
        self.text.reserve(full.text.len());
        self.ends.reserve(full.ends.len());
        full.text.shrink_to_fit();
        full.ends.shrink_to_fit();
        full
    }

    pub fn heap_bytes(&self) -> usize {
        self.text.capacity() + self.ends.capacity() * 4
    }
}

/// A query result, filled chunk by chunk while the query streams.
#[derive(Clone, Default)]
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
    /// `rows`: rows returned, or for a statement with no result columns
    /// (INSERT, UPDATE, DDL…) the rows it affected.
    Done { rows: u64, elapsed: Duration },
    /// `at`: byte offset in the SQL the error points at, when the database says.
    /// `code`: the database's own, such as `42P01`; none when it didn't come from it.
    Error { message: String, at: Option<usize>, code: Option<String> },
    /// Stopped for taking longer than the session's limit, `after`. Rows sent
    /// before it are kept.
    TimedOut { after: Duration },
    /// Stopped by `Query::cancel`. Rows sent before it are kept.
    Canceled,
}

