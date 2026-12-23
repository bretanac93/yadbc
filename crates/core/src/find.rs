//! Finding text in a result's cells, whatever its case, without a copy per cell.

use crate::Chunk;

/// What to look for, ready to compare.
#[derive(Clone, Debug, PartialEq)]
pub struct Needle(String);

impl Needle {
    /// `None` for empty text, which would be everywhere.
    pub fn new(text: &str) -> Option<Self> {
        (!text.is_empty()).then(|| Self(fold(text, false)))
    }

    /// Whether `value` contains it.
    pub fn is_in(&self, value: &str) -> bool {
        fold(value, self.0.is_ascii()).contains(&self.0)
    }
}

/// `text` in lower case, every character where it was: one whose lower case has
/// another length stays as it is. `ascii`: only ASCII letters matter, as they
/// do to an ASCII needle, which is much faster.
fn fold(text: &str, ascii: bool) -> String {
    if ascii || text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let lower = |c: char| {
        let mut all = c.to_lowercase();
        all.next().filter(|l| all.next().is_none() && l.len_utf8() == c.len_utf8()).unwrap_or(c)
    };
    text.chars().map(lower).collect()
}

impl Chunk {
    /// Calls `hit` with the row and column of each cell containing `needle`,
    /// once per cell, row by row. NULL contains nothing. These are the real
    /// values, masked columns' too: a hit there must not be shown.
    pub fn find(&self, needle: &Needle, mut hit: impl FnMut(usize, usize)) {
        // Searching the whole block at once is what makes this fast: cells are
        // only looked up where something was found.
        let text = fold(self.text(), needle.0.is_ascii());
        let mut from = 0;
        while let Some(found) = text[from..].find(&needle.0) {
            let at = from + found;
            let (row, col, cell) = self.cell_at(at);
            // Not when it runs on into the next cell.
            if at + needle.0.len() <= cell.end {
                hit(row, col);
            }
            from = cell.end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(cols: usize, cells: &[Option<&str>], needle: &str) -> Vec<(usize, usize)> {
        let mut chunk = Chunk::new(cols);
        cells.iter().for_each(|c| chunk.push(*c));
        let mut hits = vec![];
        chunk.find(&Needle::new(needle).unwrap(), |r, c| hits.push((r, c)));
        hits
    }

    #[test]
    fn finds_each_cell_once_whatever_the_case() {
        let cells = [Some("Ana ana"), None, Some(""), Some("banANA"), Some("null"), Some("x")];
        assert_eq!(found(2, &cells, "aNa"), [(0, 0), (1, 1)]);
        assert_eq!(found(2, &cells, "null"), [(2, 0)], "text, not the NULL in the first row");
        assert_eq!(found(3, &cells, "x"), [(1, 2)]);
        assert_eq!(Needle::new(""), None);
    }

    #[test]
    fn a_match_never_spans_two_cells() {
        assert_eq!(found(3, &[Some("ab"), Some("cd"), Some("bc")], "bc"), [(0, 2)]);
        // The one across the first two cells overlaps the real one.
        assert_eq!(found(2, &[Some("a"), Some("aa")], "aa"), [(0, 1)]);
        assert_eq!(found(3, &[Some("a"), None, Some("b")], "ab"), []);
    }

    #[test]
    fn folds_other_alphabets_without_moving_cells() {
        // `İ` and the Kelvin sign have a lower case of another length.
        let cells = [Some("İ\u{212a}"), Some("ÑANDÚ"), Some("ñandú"), Some("Straße")];
        assert_eq!(found(2, &cells, "ñandÚ"), [(0, 1), (1, 0)]);
        assert_eq!(found(2, &cells, "stra"), [(1, 1)]);
        assert_eq!(found(2, &cells, "SSE"), []);
        assert_eq!(found(2, &cells, "İ"), [(0, 0)]);
        assert!(Needle::new("ndú").unwrap().is_in("ÑANDÚ") && !Needle::new("o").unwrap().is_in("ÑANDÚ"));
    }
}
