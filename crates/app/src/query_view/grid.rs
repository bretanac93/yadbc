//! The results grid: what the table shows per cell.

use std::ops::RangeInclusive;

use super::*;

/// Cells longer than this are cut for display; shaping huge text every frame
/// is the easiest way to drop frames.
const MAX_CELL_CHARS: usize = 200;

#[derive(Default)]
pub(super) struct Grid {
    /// Shared with an export in progress, so it needn't copy the rows.
    pub(super) rs: Arc<ResultSet>,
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
    /// The cell being edited in place, and its input.
    pub(super) editing: Option<(usize, usize, Entity<InputState>)>,
    /// The next cell selection comes from Shift+arrows: grow the range.
    pub(super) extending: bool,
    /// The cell a Shift+click or Shift+arrow range starts from: the last one picked without Shift.
    pub(super) anchor: Option<(usize, usize)>,
    /// Selected cells, both corners included: (rows, columns).
    pub(super) range: Option<(RangeInclusive<usize>, RangeInclusive<usize>)>,
}

impl Grid {
    /// What a cell shows, staged edits included. `None` means "default" (a new row's untouched cell).
    pub(super) fn value(&self, row: usize, col: usize) -> Option<Option<&str>> {
        self.changes.value(&self.rs, row, col)
    }

    /// Swaps result `i` of the run in; false if it's already here, or if there
    /// are edits: they're kept by row number, which means another row there.
    pub(super) fn show(&mut self, exec: &mut Execution, i: usize) -> bool {
        if !self.changes.is_empty() || self.editing.is_some() {
            return false;
        }
        let (rs, swapped) = match exec.show(i, std::mem::take(&mut self.rs)) {
            Ok(rs) => (rs, true),
            Err(kept) => (kept, false),
        };
        self.rs = rs;
        swapped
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
                    .map(|r| self.rs.get(r, c).map_or(4, |s| s.chars().take(60).count()))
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
        self.rs.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rs.rows() + self.changes.added.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        let name = self.rs.columns[ix].clone();
        let width = self.widths.get(ix).copied().unwrap_or(px(120.));
        let sort = match &self.sort {
            Some((col, desc)) if *col == name => if *desc { ColumnSort::Descending } else { ColumnSort::Ascending },
            _ => ColumnSort::Default,
        };
        let column = Column::new(SharedString::from(format!("{ix}")), name).width(width);
        if self.sortable { column.sort(sort) } else { column }
    }

    fn perform_sort(&mut self, col: usize, sort: ColumnSort, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        let (Some(on_sort), Some(name)) = (self.on_sort.clone(), self.rs.columns.get(col).cloned()) else { return };
        // The view re-queries, which updates this table: not while it's mid-update.
        window.defer(cx, move |window, cx| on_sort(name, sort, window, cx));
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        Some(match self.value(row, col) {
            None => "DEFAULT".into(),
            Some(None) => "NULL".into(),
            Some(Some(s)) => s.chars().take(MAX_CELL_CHARS).collect::<String>().into(),
        })
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        if let Some((_, _, input)) = self.editing.as_ref().filter(|(r, c, _)| (*r, *c) == (row, col)) {
            return div().child(Input::new(input).xsmall().text_size(px(crate::fonts::table_size(cx))).aria_label("Cell value"));
        }
        let theme = cx.theme();
        let new_row = row >= self.rs.rows();
        let edited = new_row || self.changes.edits.contains_key(&(row, col));
        // A saved, unchanged key value links to the row it references.
        let unchanged = !edited && !self.changes.deleted.contains(&row);
        let link = (unchanged && self.rs.get(row, col).is_some())
            .then(|| self.on_follow.clone().filter(|_| self.key_columns.contains(&self.rs.columns[col])))
            .flatten();
        if let Some(on_follow) = link {
            let label = self.rs.get(row, col).unwrap_or_default();
            let label = label.lines().next().unwrap_or("").chars().take(MAX_CELL_CHARS).collect::<String>();
            let id = row * self.rs.columns.len() + col;
            // A link: dashed underline in the link colour; a click opens the row it references.
            // In a row, so the link is as wide as its text.
            return h_flex().child(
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
            Some(Some(s)) => {
                let line = s.lines().next().unwrap_or("");
                div().child(line.chars().take(MAX_CELL_CHARS).collect::<String>())
            }
        };
        if self.range.as_ref().is_some_and(|(rows, cols)| rows.contains(&row) && cols.contains(&col)) {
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

    use super::{BTreeMap, Execution, Grid, px, scale_widths};

    /// Two results of one run, as from the filter `id = 1; select * from t where id = 2`.
    #[test]
    fn edits_keep_their_result_in_the_grid() {
        let mut exec = Execution::default();
        for id in ["1", "2"] {
            exec.apply(Event::Columns(vec!["id".into()]));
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
