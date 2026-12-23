//! The results grid: what the table shows per cell.

use std::ops::RangeInclusive;

use yadbc_core::mask::PLACEHOLDER;

use super::*;

/// Cells longer than this are cut for display; shaping huge text every frame
/// is the easiest way to drop frames.
const MAX_CELL_CHARS: usize = 200;

#[derive(Default)]
pub(super) struct Grid {
    /// Shared with an export in progress, so it needn't copy the rows.
    pub(super) rs: Arc<ResultSet>,
    /// Which of its columns are shown, and where.
    pub(super) columns: Columns,
    /// How many rows of a browsed table come before `rs`, on the pages before. The
    /// tab's page can be another already, when loading it was refused.
    pub(super) first_row: usize,
    /// Which of the run's results `rs` is.
    pub(super) shown: usize,
    /// The names and arrangement of the results that were shown, by result.
    pub(super) arranged: BTreeMap<usize, (Vec<String>, Columns)>,
    /// The result shown when the SQL ran again, until it arrives, and what was
    /// selected in it once another arrived first.
    pub(super) rerun: Option<(usize, Option<TableSelection>)>,
    pub(super) on_arrange: Option<OnArrange>,
    /// By the result's column, shown or not.
    pub(super) widths: Vec<Pixels>,
    /// Header clicks sort on the server; only while browsing a table.
    pub(super) sortable: bool,
    /// Sorted column name, and whether descending.
    pub(super) sort: Option<(String, bool)>,
    pub(super) on_sort: Option<OnSort>,
    /// Columns of a foreign key in the browsed table: their cells link to the row referenced.
    pub(super) key_columns: Vec<String>,
    pub(super) on_follow: Option<OnFollow>,
    /// Edits waiting for Save; only while browsing a table with a primary key.
    pub(super) changes: Changes,
    /// The cell being edited in place (row, the result's column), and its input.
    pub(super) editing: Option<(usize, usize, Entity<InputState>)>,
    /// The next cell selection comes from Shift+arrows: grow the range.
    pub(super) extending: bool,
    /// The cell a Shift+click or Shift+arrow range starts from: the last one picked without Shift.
    pub(super) anchor: Option<(usize, usize)>,
    /// Selected cells, both corners included: (rows, places in `columns`).
    pub(super) range: Option<(RangeInclusive<usize>, RangeInclusive<usize>)>,
    /// What the open search bar looks for, and where it is.
    pub(super) search: Option<Search>,
}

impl Grid {
    /// What a cell shows, staged edits included, with masked values as the
    /// placeholder. `None` means "default" (a new row's untouched cell).
    pub(super) fn value(&self, row: usize, col: usize) -> Option<Option<&str>> {
        let masked = self.rs.is_masked(col);
        self.real_value(row, col).map(|v| v.map(|v| if masked { PLACEHOLDER } else { v }))
    }

    /// Like [`Grid::value`] with a masked cell's real value: to edit, never to show.
    pub(super) fn real_value(&self, row: usize, col: usize) -> Option<Option<&str>> {
        self.changes.value(&self.rs, row, col)
    }

    /// Whether a cell holds a masked value from the database, which can't be
    /// edited unseen. A new row's cells can: nothing is there yet.
    pub(super) fn is_locked(&self, row: usize, col: usize) -> bool {
        row < self.rs.rows() && self.rs.is_masked(col)
    }

    /// Swaps result `i` of the run in; false if it's already here, or if there
    /// are edits: they're kept by row number, which means another row there.
    pub(super) fn show(&mut self, exec: &mut Execution, i: usize) -> bool {
        if !self.changes.is_empty() || self.editing.is_some() {
            return false;
        }
        self.keep_arrangement();
        let (rs, swapped) = match exec.show(i, std::mem::take(&mut self.rs)) {
            Ok(rs) => (rs, true),
            Err(kept) => (kept, false),
        };
        self.rs = rs;
        if swapped {
            (self.shown, self.columns) = (i, Columns::all(self.rs.columns.len()));
        }
        swapped
    }

    /// The text to copy for `selection`: what's on screen, so shown columns in their order.
    pub(super) fn copied(&self, selection: TableSelection) -> Option<String> {
        let (rows, cols) = (self.rs.rows() + self.changes.added.len(), self.columns.len());
        let cell = |r, place| self.columns.at(place).and_then(|c| self.value(r, c).flatten()).unwrap_or("").to_string();
        Some(match (selection, &self.range) {
            // A range from a cell of the run before can reach past what's loaded.
            (TableSelection::Cell(..), Some((block, places))) => tsv(*block.start()..=(*block.end()).min(rows.saturating_sub(1)), places.clone(), cell),
            (TableSelection::Cell(r, place), None) => cell(r, place),
            (TableSelection::Row(r), _) => tsv(r..=r, 0..=cols.saturating_sub(1), cell),
            (TableSelection::Column(place), _) => tsv(0..=rows.saturating_sub(1), place..=place, cell),
            (TableSelection::None, _) => return None,
        })
    }

    /// A row index from the selection, whether a row or a cell is selected.
    pub(super) fn selected_row(selection: TableSelection) -> Option<usize> {
        match selection {
            TableSelection::Row(r) | TableSelection::Cell(r, _) => Some(r),
            _ => None,
        }
    }
    /// Estimate widths from the first rows instead of measuring every cell;
    /// `saved` widths, by column name, win.
    pub(super) fn fit_widths(&mut self, saved: &std::collections::BTreeMap<String, f32>, font_size: f32) {
        let sample = self.rs.rows().min(200);
        self.widths = (0..self.rs.columns.len())
            .map(|c| {
                if let Some(w) = saved.get(&self.rs.columns[c]) {
                    return px(*w);
                }
                let longest = (0..sample)
                    .map(|r| self.rs.shown(r, c).map_or(4, |s| s.chars().take(60).count()))
                    .chain([self.rs.columns[c].len() + 2])
                    .max()
                    .unwrap_or(8);
                px((longest as f32 * 8.5 + 24.).clamp(60., 420.) * (font_size / 12.))
            })
            .collect();
    }
}

impl TableDelegate for Grid {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rs.rows() + self.changes.added.len()
    }

    fn column(&self, place: usize, _: &App) -> Column {
        // The table asks only for places below `columns_count`.
        let ix = self.columns.at(place).unwrap_or_default();
        let name = self.rs.columns[ix].clone();
        let width = self.widths.get(ix).copied().unwrap_or(px(120.));
        let sort = match &self.sort {
            Some((col, desc)) if *col == name => if *desc { ColumnSort::Descending } else { ColumnSort::Ascending },
            _ => ColumnSort::Default,
        };
        // Not movable: dragging a header would reorder the table's columns but not ours.
        let column = Column::new(SharedString::from(format!("{ix}")), name).width(width).movable(false);
        // They lead `columns`, as the table needs.
        let column = if self.columns.is_pinned(ix) { column.fixed_left() } else { column };
        if self.sortable { column.sort(sort) } else { column }
    }

    fn perform_sort(&mut self, place: usize, sort: ColumnSort, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        let (Some(on_sort), Some(name)) = (self.on_sort.clone(), self.columns.at(place).and_then(|c| self.rs.columns.get(c)).cloned()) else { return };
        // The view re-queries, which updates this table: not while it's mid-update.
        window.defer(cx, move |window, cx| on_sort(name, sort, window, cx));
    }

    fn cell_label(&self, row: usize, place: usize, _: &App) -> Option<SharedString> {
        let col = self.columns.at(place)?;
        Some(match self.value(row, col) {
            None => "DEFAULT".into(),
            Some(None) => "NULL".into(),
            Some(Some(s)) => s.chars().take(MAX_CELL_CHARS).collect::<String>().into(),
        })
    }

    fn render_th(&mut self, place: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        self.render_heading(place, cx)
    }

    fn render_td(
        &mut self,
        row: usize,
        place: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(col) = self.columns.at(place) else { return div() };
        if let Some((_, _, input)) = self.editing.as_ref().filter(|(r, c, _)| (*r, *c) == (row, col)) {
            return div().child(Input::new(input).xsmall().text_size(px(crate::fonts::table_size(cx))).aria_label("Cell value"));
        }
        let theme = cx.theme();
        let new_row = row >= self.rs.rows();
        let edited = new_row || self.changes.edits.contains_key(&(row, col));
        // A saved, unchanged key value links to the row it references.
        let unchanged = !edited && !self.changes.deleted.contains(&row);
        let link = (unchanged && !self.rs.is_masked(col) && self.rs.get(row, col).is_some())
            .then(|| self.on_follow.clone().filter(|_| self.key_columns.contains(&self.rs.columns[col])))
            .flatten();
        if let Some(on_follow) = link {
            let label = self.rs.get(row, col).unwrap_or_default();
            let label = label.lines().next().unwrap_or("").chars().take(MAX_CELL_CHARS).collect::<String>();
            let id = row * self.rs.columns.len() + col;
            // A link: dashed underline in the link colour; a click opens the row it references.
            // In a row, so the link is as wide as its text.
            return h_flex().when(self.is_found(row, place), |cell| mark(cell, cx)).child(
                div()
                    .id(("follow", id))
                    .text_color(theme.link)
                    .border_b_1()
                    .border_dashed()
                    .border_color(theme.link.opacity(0.6))
                    .cursor_pointer()
                    .hover(|s| s.border_color(theme.link))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let on_follow = on_follow.clone();
                        // The view re-queries, which updates this table: not while it's mid-update.
                        window.defer(cx, move |window, cx| on_follow(row, col, window, cx));
                    })
                    .child(label),
            );
        }
        let cell = match self.value(row, col) {
            None => div().text_color(theme.muted_foreground).child("DEFAULT"),
            Some(None) => div().text_color(theme.muted_foreground).child("NULL"),
            Some(Some(s)) if self.rs.is_masked(col) => div().text_color(theme.muted_foreground).child(s.to_string()),
            Some(Some(s)) => {
                let line = s.lines().next().unwrap_or("");
                div().child(line.chars().take(MAX_CELL_CHARS).collect::<String>())
            }
        };
        let cell = if self.is_found(row, place) { mark(cell, cx) } else { cell };
        if self.range.as_ref().is_some_and(|(rows, cols)| rows.contains(&row) && cols.contains(&place)) {
            return cell.w_full().bg(theme.selection);
        }
        if self.changes.deleted.contains(&row) {
            cell.w_full().line_through().text_color(theme.danger)
        } else if edited {
            cell.w_full().bg(if new_row { theme.success } else { theme.warning }.opacity(0.18))
        } else {
            cell
        }
    }
}

/// Marks a cell the search found. Underlined too, since an edited or selected
/// cell has a background of its own.
fn mark(cell: Div, cx: &App) -> Div {
    cell.w_full().bg(cx.theme().yellow.opacity(0.3)).underline()
}

/// Scale open results without sampling rows again or changing saved column widths.
pub(super) fn scale_widths(names: &[String], widths: &mut [Pixels], saved: &BTreeMap<String, f32>, scale: f32) {
    for (name, width) in names.iter().zip(widths) {
        if !saved.contains_key(name) {
            *width *= scale;
        }
    }
}

#[cfg(test)]
mod tests {
    use yadbc_core::{Chunk, Event};

    use super::{Arc, BTreeMap, Changes, Columns, Execution, Grid, PLACEHOLDER, ResultSet, TableSelection, px, scale_widths};
    use yadbc_core::layout::TableLayout;

    /// Every surface showing a cell (the grid, its labels, the preview, copy) reads `value`.
    #[test]
    fn masked_values_never_show_but_stay_for_saving() {
        let mut rs = ResultSet::new(vec!["id".into(), "doc".into()], vec![true, true]);
        let mut chunk = Chunk::new(2);
        for v in [Some("7"), Some(r#"{"user": {"email": "ana@example.com"}}"#), Some("8"), None] {
            chunk.push(v);
        }
        rs.append(chunk);
        let mut changes = Changes::default();
        changes.add_row(2);
        changes.set(&rs, 2, 1, Some("typed".into()));
        changes.toggle_delete(&rs, 0);
        let mut grid = Grid { rs: Arc::new(rs), changes, ..Grid::default() };
        grid.fit_widths(&BTreeMap::new(), 12.);
        assert_eq!([grid.value(0, 0), grid.value(0, 1), grid.value(1, 1)], [Some(Some(PLACEHOLDER)), Some(Some(PLACEHOLDER)), Some(None)]);
        assert_eq!([grid.value(2, 1), grid.value(2, 0)], [Some(Some(PLACEHOLDER)), None], "a new row's typed and untouched cells");
        assert_eq!(grid.widths[0], grid.widths[1], "a width would give away the value's length");
        assert!(grid.is_locked(0, 1) && !grid.is_locked(2, 1));
        // The key that finds the row is the real one.
        let key = vec![("id".to_string(), Some("7".to_string()))];
        assert_eq!(grid.changes.to_changes(&grid.rs, &["id".into()]).unwrap()[0], yadbc_core::edit::Change::Delete { key });
    }

    /// With `c` pinned and `b` hidden, copies follow the screen, while staged
    /// edits and exports go by the result's own columns.
    #[test]
    fn copies_follow_the_screen_and_edits_the_result() {
        let names: Vec<String> = ["id", "b", "c"].map(String::from).into();
        let mut rs = ResultSet::new(names.clone(), vec![]);
        let mut chunk = Chunk::new(3);
        for v in ["1", "b1", "c1", "2", "b2", "c2"] {
            chunk.push(Some(v));
        }
        rs.append(chunk);
        let layout = TableLayout { pinned: vec!["c".into()], hidden: vec!["b".into()], ..TableLayout::default() };
        let mut grid = Grid { rs: Arc::new(rs), columns: Columns::laid_out(&names, &layout), ..Grid::default() };
        assert_eq!(grid.copied(TableSelection::Row(0)).unwrap(), "c1\t1");
        assert_eq!(grid.copied(TableSelection::Column(0)).unwrap(), "c1\nc2");
        assert_eq!(grid.copied(TableSelection::Cell(1, 1)).unwrap(), "2");
        grid.range = Some((0..=1, 0..=1));
        assert_eq!(grid.copied(TableSelection::Cell(1, 1)).unwrap(), "c1\t1\nc2\t2");
        grid.range = Some((0..=9, 0..=1));
        assert_eq!(grid.copied(TableSelection::Cell(1, 1)).unwrap(), "c1\t1\nc2\t2", "only rows there are");
        let col = grid.columns.at(0).unwrap();
        grid.changes.set(&grid.rs, 0, col, Some("new".into()));
        let key = vec![("id".to_string(), Some("1".to_string()))];
        let set = vec![("c".to_string(), Some("new".to_string()))];
        assert_eq!(grid.changes.to_changes(&grid.rs, &["id".into()]).unwrap(), [yadbc_core::edit::Change::Update { key, set }]);
        let mut csv = vec![];
        yadbc_core::export::write(&grid.rs, 0..grid.rs.rows(), &yadbc_core::export::Format::Csv, &mut csv, &Default::default()).unwrap();
        assert!(csv.starts_with(b"id,b,c"), "an export has every column");
    }

    /// Two results of one run, as from the filter `id = 1; select * from t where id = 2`.
    #[test]
    fn edits_keep_their_result_in_the_grid() {
        let mut exec = Execution::default();
        for id in ["1", "2"] {
            exec.apply(Event::Columns(ResultSet::new(vec!["id".into()], vec![])));
            let mut chunk = Chunk::new(1);
            chunk.push(Some(id));
            exec.apply(Event::Rows(chunk));
        }
        let mut grid = Grid::default();
        assert!(grid.show(&mut exec, 0));
        grid.changes.toggle_delete(&grid.rs, 0);
        let staged = grid.changes.to_changes(&grid.rs, &["id".into()]).unwrap();
        assert!(!grid.show(&mut exec, 1));
        assert_eq!((exec.shown(), grid.rs.get(0, 0)), (0, Some("1")));
        assert_eq!(grid.changes.to_changes(&grid.rs, &["id".into()]).unwrap(), staged);
        grid.changes.discard();
        assert!(grid.show(&mut exec, 1));
        assert_eq!((exec.shown(), grid.rs.get(0, 0)), (1, Some("2")));
    }

    #[test]
    fn font_resize_preserves_saved_widths_and_reverses_on_discard() {
        let names = ["id".into(), "name".into()];
        let saved = BTreeMap::from([("id".into(), 80.)]);
        let mut widths = [px(80.), px(120.)];
        scale_widths(&names, &mut widths, &saved, 1.5);
        assert_eq!(widths, [px(80.), px(180.)]);
        scale_widths(&names, &mut widths, &saved, 1. / 1.5);
        assert_eq!(widths, [px(80.), px(120.)]);
    }
}
