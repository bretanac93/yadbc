//! Which of a result's columns the grid shows, and in what order. The table
//! component counts the columns it shows, so its positions (the selection, the
//! range, its events) are places here; everything else (staged edits, widths,
//! masking) goes by the column's index in the result.

#[derive(Default)]
pub(super) struct Columns {
    /// The result's column at each place.
    order: Vec<usize>,
}

impl Columns {
    /// All `count` columns, in the result's order.
    pub(super) fn all(count: usize) -> Self {
        Self { order: (0..count).collect() }
    }

    /// How many are shown.
    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    /// The result's column shown at `place`.
    pub(super) fn at(&self, place: usize) -> Option<usize> {
        self.order.get(place).copied()
    }

    /// `values` as the table gives them, one per place, put by result column
    /// over `old`: a column that isn't shown keeps its own.
    pub(super) fn by_result<T: Clone>(&self, values: &[T], old: &[T]) -> Vec<T> {
        let mut out = old.to_vec();
        for (&col, value) in self.order.iter().zip(values) {
            if let Some(slot) = out.get_mut(col) {
                *slot = value.clone();
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Columns;

    #[test]
    fn places_and_result_columns_convert() {
        let columns = Columns { order: vec![2, 0] };
        assert_eq!((columns.len(), columns.at(0), columns.at(1), columns.at(2)), (2, Some(2), Some(0), None));
        assert_eq!(columns.by_result(&[30, 10], &[1, 2, 3]), [10, 2, 30], "the hidden column keeps its value");
        assert_eq!(Columns::all(2).order, [0, 1]);
    }
}
