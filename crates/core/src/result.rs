//! Query results as they stream in: rows in chunks, with one allocation for a chunk's text.

use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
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
    /// Cells holding the size of a binary value rather than the value, in order.
    sizes: Vec<u32>,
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

    /// A binary value, kept only as its size: all that's ever shown of it.
    pub(crate) fn push_size(&mut self, bytes: usize) {
        self.sizes.push(self.ends.len() as u32);
        self.push_fmt(format_args!("<blob {bytes} bytes>"));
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

    /// All the cells' text, one after another.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// The cell holding byte `at` of [`Chunk::text`]: its row, column and the
    /// range of its text. `at` must be inside the text.
    pub(crate) fn cell_at(&self, at: usize) -> (usize, usize, std::ops::Range<usize>) {
        // Empty and NULL cells end where the one before does, so they're passed over.
        let i = self.ends.partition_point(|end| (end & !NULL) as usize <= at);
        let start = if i == 0 { 0 } else { self.ends[i - 1] & !NULL };
        (i / self.cols, i % self.cols, start as usize..(self.ends[i] & !NULL) as usize)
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
        full.sizes.shrink_to_fit();
        full
    }

    pub fn heap_bytes(&self) -> usize {
        self.text.capacity() + (self.ends.capacity() + self.sizes.capacity()) * 4
    }
}

/// A query result, filled chunk by chunk while the query streams.
#[derive(Clone, Default)]
pub struct ResultSet {
    pub columns: Vec<String>,
    /// Whether each column's values are hidden, see [`crate::mask`].
    masked: Vec<bool>,
    /// What the database calls each column's type, where it said.
    types: Vec<Option<String>>,
    /// Shared, so that whatever still reads the rows while more arrive (a search,
    /// an export) costs a copy of this list, never of the cells.
    chunks: Vec<Arc<Chunk>>,
    /// First row index of each chunk, for binary search.
    starts: Vec<usize>,
    rows: usize,
}

impl ResultSet {
    /// `masked` says which of `columns` are; ones past its end aren't.
    pub fn new(columns: Vec<String>, masked: Vec<bool>) -> Self {
        Self { columns, masked, ..Default::default() }
    }

    /// The same result with its columns' types; ones past its end aren't known.
    pub fn with_types(self, types: Vec<Option<String>>) -> Self {
        Self { types, ..self }
    }

    /// Column `col`'s type as the database names it; `None` when it didn't say.
    pub fn data_type(&self, col: usize) -> Option<&str> {
        self.types.get(col)?.as_deref()
    }

    /// Whether column `col`'s values must not be shown, copied or exported.
    pub fn is_masked(&self, col: usize) -> bool {
        self.masked.get(col).copied().unwrap_or(false)
    }

    /// A cell as it may be shown: a masked value as [`crate::mask::PLACEHOLDER`].
    pub fn shown(&self, row: usize, col: usize) -> Option<&str> {
        let value = self.get(row, col)?;
        Some(if self.is_masked(col) { crate::mask::PLACEHOLDER } else { value })
    }

    pub fn append(&mut self, chunk: Chunk) {
        self.starts.push(self.rows);
        self.rows += chunk.rows();
        self.chunks.push(Arc::new(chunk));
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    /// The rows in blocks, in order. Later rows only add blocks to the end.
    /// They hold real values, masked columns' too.
    pub fn chunks(&self) -> &[Arc<Chunk>] {
        &self.chunks
    }

    /// A cell's real value, even in a masked column: for saving and links, never to show.
    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        let c = self.starts.partition_point(|&s| s <= row) - 1;
        self.chunks[c].get(row - self.starts[c], col)
    }

    /// The cells of `rows` (row, column) that hold a binary value's size, not
    /// the value itself. Masked ones aren't told apart.
    pub(crate) fn sizes(&self, rows: Range<usize>) -> impl Iterator<Item = (usize, usize)> {
        // Only the chunks that `rows` reaches: a result can have millions of these.
        let end = self.starts.partition_point(|&start| start < rows.end);
        let first = self.starts.partition_point(|&start| start <= rows.start).saturating_sub(1).min(end);
        self.chunks[first..end]
            .iter()
            .zip(&self.starts[first..end])
            .flat_map(|(chunk, start)| chunk.sizes.iter().map(move |&cell| (start + cell as usize / chunk.cols, cell as usize % chunk.cols)))
            .filter(move |(row, col)| rows.contains(row) && !self.is_masked(*col))
    }

    pub fn heap_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.heap_bytes()).sum()
    }
}

pub enum Event {
    /// A new result begins, with no rows yet: append later `Rows` to it. They hold
    /// real values, so what's shown must come from [`ResultSet::shown`].
    Columns(ResultSet),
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

/// 50000 -> "50,000".
pub fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A row count for results, notices and agent responses.
pub fn row_count(n: u64) -> String {
    format!("{} {}", fmt_count(n), if n == 1 { "row" } else { "rows" })
}
