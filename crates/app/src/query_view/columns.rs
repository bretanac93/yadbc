//! Which of a result's columns the grid shows, and in what order. The table
//! component counts the columns it shows, so its positions (the selection, the
//! range, its events) are places here; everything else (staged edits, widths,
//! masking) goes by the column's index in the result.

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use yadbc_core::layout::TableLayout;

use super::*;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Columns {
    /// The result's column at each place: the pinned ones, then the rest.
    order: Vec<usize>,
    /// In the order they were pinned. A hidden one stays, to come back pinned.
    pinned: Vec<usize>,
    hidden: BTreeSet<usize>,
}

/// A change to which columns are shown and where, by the result's column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Arrange {
    Pin(usize),
    Unpin(usize),
    Hide(usize),
    Show(usize),
    ShowAll,
    /// Every column in the result's order, at its first width.
    Reset,
}

pub(super) type OnArrange = Rc<dyn Fn(Arrange, &mut Window, &mut App)>;

impl Columns {
    /// All `count` columns, in the result's order.
    pub(super) fn all(count: usize) -> Self {
        Self::arranged(count, vec![], BTreeSet::new())
    }

    fn arranged(count: usize, pinned: Vec<usize>, hidden: BTreeSet<usize>) -> Self {
        let rest = (0..count).filter(|c| !pinned.contains(c));
        let order = pinned.iter().copied().chain(rest).filter(|c| !hidden.contains(c)).collect();
        Self { order, pinned, hidden }
    }

    /// The columns called `names` as `layout` keeps them. A name in it that the
    /// result no longer has is skipped, and a column it doesn't know is shown.
    pub(super) fn laid_out(names: &[String], layout: &TableLayout) -> Self {
        let called = |name: &String| (0..names.len()).filter(|&c| names[c] == *name).collect::<Vec<_>>();
        let mut pinned = vec![];
        for col in layout.pinned.iter().flat_map(called) {
            if !pinned.contains(&col) {
                pinned.push(col);
            }
        }
        let mut hidden: BTreeSet<_> = layout.hidden.iter().flat_map(called).collect();
        // The columns that were shown are gone: an empty grid would look like an empty table.
        if hidden.len() == names.len() {
            hidden.clear();
        }
        Self::arranged(names.len(), pinned, hidden)
    }

    /// Puts the arrangement in `layout`, by name. Names the result no longer has go.
    fn save_to(&self, names: &[String], layout: &mut TableLayout) {
        let name = |&c: &usize| names.get(c).cloned();
        layout.pinned = self.pinned.iter().filter_map(name).collect();
        layout.hidden = self.hidden.iter().filter_map(name).collect();
    }

    /// The columns after `change`; `None` if it can't be made, as when it would
    /// hide the last one shown.
    fn changed(&self, change: Arrange) -> Option<Self> {
        let count = self.order.len() + self.hidden.len();
        let (mut pinned, mut hidden) = (self.pinned.clone(), self.hidden.clone());
        match change {
            Arrange::Pin(c) if c < count && !pinned.contains(&c) => pinned.push(c),
            Arrange::Unpin(c) if pinned.contains(&c) => pinned.retain(|&p| p != c),
            Arrange::Hide(c) if self.can_hide() && self.order.contains(&c) => {
                hidden.insert(c);
            }
            Arrange::Show(c) if hidden.contains(&c) => {
                hidden.remove(&c);
            }
            Arrange::ShowAll => hidden.clear(),
            Arrange::Reset => (pinned, hidden) = Default::default(),
            _ => return None,
        }
        Some(Self::arranged(count, pinned, hidden))
    }

    /// How many are shown.
    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    /// The result's column shown at `place`.
    pub(super) fn at(&self, place: usize) -> Option<usize> {
        self.order.get(place).copied()
    }

    /// Where the result's column `col` is shown, if it is.
    pub(super) fn place_of(&self, col: usize) -> Option<usize> {
        self.order.iter().position(|&c| c == col)
    }

    pub(super) fn is_pinned(&self, col: usize) -> bool {
        self.pinned.contains(&col)
    }

    /// Whether a column can be hidden: one always stays.
    fn can_hide(&self) -> bool {
        self.order.len() > 1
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

/// `selection` with its column, if it has one, put through `to`; nothing is
/// selected when that has no answer.
pub(super) fn map_column(selection: TableSelection, to: impl Fn(usize) -> Option<usize>) -> TableSelection {
    match selection {
        TableSelection::Cell(row, c) => to(c).map_or(TableSelection::None, |c| TableSelection::Cell(row, c)),
        TableSelection::Column(c) => to(c).map_or(TableSelection::None, TableSelection::Column),
        TableSelection::Row(_) | TableSelection::None => selection,
    }
}

/// Where a cell selection goes when `to` gives the columns' new places.
#[derive(Debug, PartialEq)]
struct Moved {
    /// The selected cell's place.
    place: usize,
    /// The place of the range's opposite corner, if there's still a range.
    anchor: Option<usize>,
}

/// Moves the cell selected at `place`, and the places of its `range`. The cell
/// stays on its column, as edits go to it, or nothing is selected. The range
/// stays while it's still a block on screen with the cell at one end.
fn move_cell(place: usize, range: Option<RangeInclusive<usize>>, to: impl Fn(usize) -> Option<usize>) -> Option<Moved> {
    let place = to(place)?;
    let mut places: Vec<_> = range.into_iter().flatten().filter_map(&to).collect();
    places.sort_unstable();
    let anchor = match (places.first(), places.last()) {
        (Some(&first), Some(&last)) if last - first + 1 == places.len() => {
            if place == first { Some(last) } else { (place == last).then_some(first) }
        }
        _ => None,
    };
    Some(Moved { place, anchor })
}

/// The column of `after` that is `before`'s column `col`: the one with its name,
/// or of several the same one in turn; none if there are more or fewer now.
fn same_column(before: &[String], after: &[String], col: usize) -> Option<usize> {
    let name = before.get(col)?;
    let called = |names: &[String]| (0..names.len()).filter(|&c| names[c] == *name).collect::<Vec<_>>();
    let (old, new) = (called(before), called(after));
    if old.len() != new.len() {
        return None;
    }
    new.get(old.iter().position(|&c| c == col)?).copied()
}

/// A browsed table's selection, to make again when it's back: its columns may
/// have changed or moved meanwhile, so the column is kept by name.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Selected {
    selection: TableSelection,
    column: Option<String>,
}

impl Selected {
    pub(super) const NONE: Self = Self { selection: TableSelection::None, column: None };

    pub(super) fn new(selection: TableSelection, columns: &Columns, names: &[String]) -> Self {
        let column = match selection {
            TableSelection::Cell(_, place) | TableSelection::Column(place) => columns.at(place).and_then(|c| names.get(c)).cloned(),
            TableSelection::Row(_) | TableSelection::None => None,
        };
        Self { selection, column }
    }

    /// The selection among `columns`, called `names`; nothing if its column is gone or hidden.
    pub(super) fn again(&self, columns: &Columns, names: &[String]) -> TableSelection {
        map_column(self.selection, |_| columns.place_of(names.iter().position(|n| Some(n) == self.column.as_ref())?))
    }
}

/// Selects the same columns again after they moved, `to` giving their new places.
fn reselect(t: &mut TableState<Grid>, to: impl Fn(usize) -> Option<usize>, cx: &mut Context<TableState<Grid>>) {
    let selection = t.selection();
    let TableSelection::Cell(row, place) = selection else {
        let moved = map_column(selection, to);
        if moved != selection {
            t.set_selection(moved, cx);
        }
        return;
    };
    let grid = t.delegate_mut();
    let range = grid.range.take().map(|(_, places)| places);
    let Some(moved) = move_cell(place, range, to) else { return t.clear_selection(cx) };
    // Selecting the cell reports it, and the view then makes the range again from the anchor.
    let anchor_row = grid.anchor.map_or(row, |(r, _)| r);
    grid.anchor = moved.anchor.map(|place| (anchor_row, place));
    grid.extending = moved.anchor.is_some();
    t.set_selected_cell(row, moved.place, cx);
}

/// What to call column `col` in menus and controls: names can repeat in a result, or be empty.
pub(super) fn title(names: &[String], col: usize) -> String {
    let name = names.get(col).map_or("", String::as_str);
    match names.iter().filter(|n| *n == name).count() {
        _ if name.is_empty() => format!("Column {}", col + 1),
        0 | 1 => name.to_string(),
        _ => format!("{name} (column {})", col + 1),
    }
}

/// An item that makes `change`.
fn item(label: impl Into<SharedString>, change: Arrange, on_arrange: &OnArrange) -> PopupMenuItem {
    let on_arrange = on_arrange.clone();
    PopupMenuItem::new(label).on_click(move |_, window, cx| on_arrange(change, window, cx))
}

impl Grid {
    /// Keeps the arrangement of the result shown, before another takes its place.
    pub(super) fn keep_arrangement(&mut self) {
        if !self.rs.columns.is_empty() {
            self.arranged.insert(self.shown, (self.rs.columns.clone(), self.columns.clone()));
        }
    }

    /// Before another run: keeps the arrangements of `exec`'s results, also of
    /// those not shown in it, and forgets those of the runs before.
    pub(super) fn end_run(&mut self, exec: &Execution) {
        self.keep_arrangement();
        self.rerun = (!self.rs.columns.is_empty()).then_some((self.shown, None));
        let rs = &self.rs;
        self.arranged.retain(|&i, (names, _)| exec.columns(i, rs) == Some(&names[..]));
    }

    /// Arranges the columns of the result just shown, and gives what stays
    /// selected of `selection`. A browsed table has its `saved` layout; another
    /// result has the arrangement it had, in this run or the one before, if it
    /// still gives the same columns. Only the same result run again keeps a
    /// selection; it waits while the results before that one come and go.
    fn lay_out(&mut self, saved: Option<&TableLayout>, selection: TableSelection) -> TableSelection {
        let names = &self.rs.columns;
        let before = self.arranged.get(&self.shown);
        self.columns = match (saved, before) {
            (Some(layout), _) => Columns::laid_out(names, layout),
            (None, Some((old, columns))) if old == names => columns.clone(),
            (None, _) => Columns::all(names.len()),
        };
        let Some((result, waiting)) = self.rerun.take() else { return TableSelection::None };
        let selection = waiting.unwrap_or(selection);
        if result != self.shown {
            self.rerun = Some((result, Some(selection)));
            return TableSelection::None;
        }
        let Some((old, columns)) = before else { return TableSelection::None };
        map_column(selection, |place| self.columns.place_of(same_column(old, names, columns.at(place)?)?))
    }

    /// Drops a range that reaches past the last row. Whether `selection` can stay:
    /// its row is there, or it has none.
    pub(super) fn forget_missing_rows(&mut self, selection: TableSelection) -> bool {
        let rows = self.rs.rows() + self.changes.added.len();
        let past = |row: usize| row >= rows;
        let stays = !Self::selected_row(selection).is_some_and(past);
        if !stays || self.anchor.is_some_and(|(row, _)| past(row)) || self.range.as_ref().is_some_and(|(r, _)| past(*r.end())) {
            // The cell left is a new range's start, as when it's clicked.
            self.anchor = match selection {
                TableSelection::Cell(row, place) if stays => Some((row, place)),
                _ => None,
            };
            self.range = None;
        }
        stays
    }

    /// A column's header: its name, and a menu to pin or hide it, which shows
    /// under the mouse, or as a pin on a pinned column.
    pub(super) fn render_heading(&self, place: usize, cx: &App) -> Div {
        const GROUP: &str = "column-heading";
        let Some(col) = self.columns.at(place) else { return div() };
        let name = SharedString::from(&self.rs.columns[col]);
        let heading = h_flex().group(GROUP).relative().w_full().min_w_0().child(div().flex_1().min_w_0().truncate().child(name.clone()));
        let Some(on_arrange) = self.on_arrange.clone() else { return heading };
        let label = format!("Arrange {}", title(&self.rs.columns, col));
        let (pinned, can_hide, any_hidden) = (self.columns.is_pinned(col), self.columns.can_hide(), !self.columns.hidden.is_empty());
        let button = Button::new(("column-menu", col))
            .xsmall()
            .ghost()
            .icon(if pinned { Icon::empty().path("icons/pin.svg") } else { Icon::new(IconName::ChevronDown) })
            .accessibility_label(label)
            .tooltip("Pin or hide column")
            .when(!pinned, |b| b.bg(cx.theme().background.blend(cx.theme().table_head)).opacity(0.).group_hover(GROUP, |s| s.opacity(1.)).focus_visible(|s| s.opacity(1.)))
            .dropdown_menu(move |menu, _, _| {
                let pin = if pinned { ("Unpin column", Arrange::Unpin(col)) } else { ("Pin column", Arrange::Pin(col)) };
                menu.item(item(pin.0, pin.1, &on_arrange))
                    .item(item("Hide column", Arrange::Hide(col), &on_arrange).disabled(!can_hide))
                    .separator()
                    .when(any_hidden, |menu| menu.item(item("Show all columns", Arrange::ShowAll, &on_arrange)))
                    .item(item("Reset columns", Arrange::Reset, &on_arrange))
            });
        heading.child(
            div()
                // Over the end of the name rather than beside it, so names keep their room.
                .when(!pinned, |d| d.absolute().right_0())
                // A press here is the menu's: the header would select the column.
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                // The menu is a control, so not in the grid's font.
                .font_family(cx.theme().font_family.clone())
                .text_sm()
                .child(button),
        )
    }
}

impl QueryView {
    /// Changes which columns the grid shows, keeping what's selected, being
    /// edited and staged on its columns, and remembers it for a browsed table.
    pub(super) fn arrange(&mut self, change: Arrange, window: &mut Window, cx: &mut Context<Self>) {
        let Some(columns) = self.table.read(cx).delegate().columns.changed(change) else { return };
        // Its cell may be going out of sight.
        self.keep_open_edit(window, cx);
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            let old = std::mem::replace(&mut grid.columns, columns.clone());
            if change == Arrange::Reset {
                grid.fit_widths(&BTreeMap::new(), crate::fonts::table_size(cx));
            }
            t.refresh(cx);
            reselect(t, |place| columns.place_of(old.at(place)?), cx);
        });
        let names = self.table.read(cx).delegate().rs.columns.clone();
        self.save_layout(|l| {
            columns.save_to(&names, l);
            if change == Arrange::Reset {
                l.widths.clear();
            }
        });
        // With a row selected the table reports no change of its own.
        self.follow_search(cx);
        cx.notify();
    }

    /// Lays out the result just put in the grid; `saved` is a browsed table's layout.
    pub(super) fn lay_out(&mut self, saved: Option<&TableLayout>, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let selection = t.selection();
            let kept = t.delegate_mut().lay_out(saved, selection);
            t.refresh(cx);
            if kept != selection {
                t.set_selection(kept, cx);
            }
        });
    }

    /// "2 hidden" in the status bar, to bring columns back.
    pub(super) fn hidden_columns(&self, cx: &App) -> Option<impl IntoElement> {
        let grid = self.table.read(cx).delegate();
        let on_arrange = grid.on_arrange.clone()?;
        let hidden: Vec<_> = grid.columns.hidden.iter().map(|&c| (c, title(&grid.rs.columns, c))).collect();
        (!hidden.is_empty()).then(|| {
            Button::new("hidden-columns")
                .xsmall()
                .ghost()
                .label(format!("{} hidden", hidden.len()))
                .tooltip("Show hidden columns")
                .dropdown_menu(move |menu: PopupMenu, _, _| {
                    let menu = menu.max_w(px(360.)).max_h(px(320.)).scrollable(true);
                    let menu = menu.item(item("Show all columns", Arrange::ShowAll, &on_arrange)).separator();
                    hidden.iter().fold(menu, |menu, (c, name)| menu.item(item(name, Arrange::Show(*c), &on_arrange)))
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use yadbc_core::{Chunk, Event};

    use super::{Arc, Arrange, Columns, Execution, Grid, Moved, RangeInclusive, ResultSet, Selected, TableLayout, TableSelection, map_column, move_cell, same_column, title};

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn layout(pinned: &[&str], hidden: &[&str]) -> TableLayout {
        TableLayout { pinned: names(pinned), hidden: names(hidden), ..TableLayout::default() }
    }

    fn arrange(columns: Columns, changes: &[Arrange]) -> Columns {
        changes.iter().fold(columns, |c, &change| c.changed(change).unwrap_or_else(|| panic!("{change:?} on {c:?}")))
    }

    #[test]
    fn places_and_result_columns_convert() {
        let columns = arrange(Columns::all(3), &[Arrange::Pin(2), Arrange::Hide(1)]);
        assert_eq!((columns.len(), columns.at(0), columns.at(1), columns.at(2)), (2, Some(2), Some(0), None));
        assert_eq!((columns.place_of(2), columns.place_of(0), columns.place_of(1)), (Some(0), Some(1), None));
        assert_eq!(columns.by_result(&[30, 10], &[1, 2, 3]), [10, 2, 30], "the hidden column keeps its value");
        assert_eq!(Columns::all(2).order, [0, 1]);
    }

    #[test]
    fn pinned_columns_lead_and_come_back_pinned() {
        let columns = arrange(Columns::all(4), &[Arrange::Pin(3), Arrange::Pin(1)]);
        assert_eq!(columns.order, [3, 1, 0, 2]);
        let hidden = arrange(columns, &[Arrange::Hide(3), Arrange::Hide(0)]);
        assert_eq!(hidden.order, [1, 2]);
        assert_eq!(arrange(hidden.clone(), &[Arrange::Show(3)]).order, [3, 1, 2]);
        assert_eq!(arrange(hidden.clone(), &[Arrange::Unpin(1), Arrange::ShowAll]).order, [3, 0, 1, 2]);
        assert_eq!(arrange(hidden, &[Arrange::Reset]), Columns::all(4));
    }

    #[test]
    fn the_last_shown_column_stays() {
        let columns = arrange(Columns::all(2), &[Arrange::Pin(0), Arrange::Hide(1)]);
        assert_eq!(columns.changed(Arrange::Hide(0)), None);
        assert_eq!(Columns::default().changed(Arrange::Pin(0)), None, "no result, no columns");
    }

    #[test]
    fn layouts_follow_names() {
        let before = names(&["id", "name", "email", "note"]);
        let columns = Columns::laid_out(&before, &layout(&["email"], &["note", "name"]));
        assert_eq!(columns.order, [2, 0]);
        // `email` became `mail`, `note` was dropped, `age` was added and the rest moved.
        let after = names(&["age", "name", "id", "mail"]);
        let columns = Columns::laid_out(&after, &layout(&["email"], &["note", "name"]));
        assert_eq!(columns.order, [0, 2, 3], "only what's still there under its name");
        let mut saved = layout(&["email"], &["note", "name"]);
        arrange(columns, &[Arrange::Pin(3)]).save_to(&after, &mut saved);
        assert_eq!(saved, layout(&["mail"], &["name"]), "names that are gone go with the next change");
    }

    #[test]
    fn a_layout_never_hides_everything() {
        let left = names(&["a", "b"]);
        assert_eq!(Columns::laid_out(&left, &layout(&[], &["b", "a", "gone"])), Columns::all(2));
    }

    #[test]
    fn columns_with_one_name_are_told_apart() {
        let same = names(&["id", "name", "id", ""]);
        let columns = arrange(Columns::all(4), &[Arrange::Pin(2), Arrange::Hide(0)]);
        assert_eq!(columns.order, [2, 1, 3], "each on its own");
        assert_eq!([0, 1, 2, 3].map(|c| title(&same, c)), ["id (column 1)", "name", "id (column 3)", "Column 4"]);
        // A name is all a file keeps; a name listed twice pins once.
        assert_eq!(Columns::laid_out(&same, &layout(&["id", "id"], &[])).order, [0, 2, 1, 3]);
    }

    #[test]
    fn selections_follow_their_columns() {
        let old = Columns::all(5);
        let after = |changes: &[Arrange], place, range| {
            let new = arrange(old.clone(), changes);
            move_cell(place, range, |p| new.place_of(old.at(p)?))
        };
        let cell = |place| Some(Moved { place, anchor: None });
        let range = |anchor, place| Some(Moved { place, anchor: Some(anchor) });
        assert_eq!(after(&[Arrange::Pin(3)], 3, None), cell(0));
        assert_eq!(after(&[Arrange::Hide(0)], 3, None), cell(2));
        assert_eq!(after(&[Arrange::Hide(3)], 3, None), None);
        // Columns 1 to 3, extended from 1 to 3 and the other way round.
        assert_eq!(after(&[Arrange::Pin(4)], 3, Some(1..=3)), range(2, 4));
        assert_eq!(after(&[Arrange::Pin(4)], 1, Some(1..=3)), range(4, 2));
        assert_eq!(after(&[Arrange::Hide(2)], 3, Some(1..=3)), range(1, 2), "what's left is still a block");
        assert_eq!(after(&[Arrange::Hide(3)], 3, Some(1..=3)), None, "never on to another column");
        assert_eq!(after(&[Arrange::Hide(1)], 3, Some(1..=3)), range(1, 2), "the other end went");
        assert_eq!(after(&[Arrange::Pin(2)], 3, Some(1..=3)), cell(3), "no longer side by side");
        assert_eq!(after(&[Arrange::Pin(2)], 2, Some(2..=2)), range(0, 0), "several rows of one column");
        assert_eq!(map_column(TableSelection::Row(7), |_| None), TableSelection::Row(7));
        assert_eq!(map_column(TableSelection::Column(1), |_| None), TableSelection::None);
    }

    /// Every order of `cols`.
    fn orders(cols: &[usize]) -> Vec<Vec<usize>> {
        if cols.is_empty() {
            return vec![vec![]];
        }
        let rest = |c: usize| cols.iter().copied().filter(|&o| o != c).collect::<Vec<_>>();
        cols.iter().flat_map(|&c| orders(&rest(c)).into_iter().map(move |o| [vec![c], o].concat())).collect()
    }

    /// Set NULL, paste and typing go to the selected cell, so whatever the
    /// arrangement it's the same column or none.
    #[test]
    fn the_selected_cell_never_changes_column() {
        const COLS: usize = 4;
        let old = Columns::all(COLS);
        for order in orders(&[0, 1, 2, 3]) {
            for hidden in 0..1 << COLS {
                let new = Columns::arranged(COLS, order.clone(), (0..COLS).filter(|c| hidden & (1 << c) != 0).collect());
                for (start, end) in (0..COLS).flat_map(|s| (s..COLS).map(move |e| (s, e))) {
                    for cell in [start, end] {
                        let moved = move_cell(cell, Some(start..=end), |p| new.place_of(old.at(p)?));
                        let case = format!("{start}..={end} from {cell}, now {:?}", new.order);
                        assert_eq!(moved.as_ref().and_then(|m| new.at(m.place)), new.place_of(cell).map(|_| cell), "{case}");
                        let Some(Moved { place, anchor: Some(anchor) }) = moved else { continue };
                        let mut cols: Vec<_> = (place.min(anchor)..=place.max(anchor)).filter_map(|p| new.at(p)).collect();
                        cols.sort_unstable();
                        let shown: Vec<_> = (start..=end).filter(|&c| new.place_of(c).is_some()).collect();
                        assert_eq!(cols, shown, "the range has the same columns: {case}");
                    }
                }
            }
        }
        // C selected, extended to A, then B pinned: B, A, C.
        let pinned = arrange(Columns::all(3), &[Arrange::Pin(1)]);
        assert_eq!(move_cell(0, Some(0..=2), |p| pinned.place_of(p)), Some(Moved { place: 1, anchor: None }));
    }

    #[test]
    fn same_names_match_in_turn() {
        let before = names(&["id", "name", "id"]);
        assert_eq!([0, 1, 2].map(|c| same_column(&before, &before, c)), [Some(0), Some(1), Some(2)]);
        let more = names(&["name", "id", "note", "id"]);
        assert_eq!([0, 1, 2].map(|c| same_column(&before, &more, c)), [Some(1), Some(0), Some(3)]);
        assert_eq!([0, 1, 2].map(|c| same_column(&before, &names(&["id", "name"]), c)), [None, Some(1), None], "which id is left?");
    }

    #[test]
    fn back_selects_the_column_by_name() {
        let before = names(&["id", "name", "note"]);
        let columns = arrange(Columns::all(3), &[Arrange::Pin(2)]);
        let left = Selected::new(TableSelection::Cell(4, 0), &columns, &before);
        assert_eq!(left.again(&columns, &before), TableSelection::Cell(4, 0));
        let after = names(&["note", "age", "id"]);
        assert_eq!(left.again(&Columns::all(3), &after), TableSelection::Cell(4, 0));
        assert_eq!(left.again(&arrange(Columns::all(3), &[Arrange::Pin(2)]), &after), TableSelection::Cell(4, 1));
        assert_eq!(left.again(&arrange(Columns::all(3), &[Arrange::Hide(0)]), &after), TableSelection::None);
        assert_eq!(left.again(&Columns::all(2), &names(&["id", "name"])), TableSelection::None, "gone");
        let row = Selected::new(TableSelection::Row(4), &columns, &before);
        assert_eq!(row.again(&Columns::all(2), &names(&["id", "name"])), TableSelection::Row(4));
    }

    /// Runs statements giving `results`, by column names, after `exec`, and shows the first.
    fn run(grid: &mut Grid, exec: &mut Execution, results: &[&[&str]]) {
        grid.end_run(exec);
        *exec = Execution::default();
        for result in results {
            exec.apply(Event::Columns(ResultSet::new(names(result), vec![])));
        }
        (grid.rs, grid.columns) = (Arc::default(), Columns::default());
        assert!(grid.show(exec, 0));
    }

    /// Shows result `i` of the run, laid out.
    fn open(grid: &mut Grid, exec: &mut Execution, i: usize) {
        assert!(grid.show(exec, i));
        grid.lay_out(None, TableSelection::None);
    }

    #[test]
    fn an_arrangement_lasts_until_a_run_without_its_result() {
        let (mut grid, mut exec) = (Grid::default(), Execution::default());
        let hide_y = |grid: &mut Grid, exec: &mut Execution| {
            run(grid, exec, &[&["a"], &["x", "y"]]);
            grid.lay_out(None, TableSelection::None);
            open(grid, exec, 1);
            grid.columns = arrange(Columns::all(2), &[Arrange::Hide(1)]);
            open(grid, exec, 0);
        };
        hide_y(&mut grid, &mut exec);
        // Run again twice without opening Result 2: it's still arranged.
        for _ in 0..2 {
            run(&mut grid, &mut exec, &[&["a"], &["x", "y"]]);
            grid.lay_out(None, TableSelection::None);
        }
        open(&mut grid, &mut exec, 1);
        assert_eq!(grid.columns, arrange(Columns::all(2), &[Arrange::Hide(1)]));
        // A run without that result, or with another in its place, forgets it.
        let between: [&[&[&str]]; 2] = [&[&["b"]], &[&["b"], &["z"]]];
        for results in between {
            hide_y(&mut grid, &mut exec);
            run(&mut grid, &mut exec, results);
            grid.lay_out(None, TableSelection::None);
            run(&mut grid, &mut exec, &[&["c"], &["x", "y"]]);
            grid.lay_out(None, TableSelection::None);
            open(&mut grid, &mut exec, 1);
            assert_eq!(grid.columns, Columns::all(2));
        }
    }

    #[test]
    fn each_result_keeps_its_arrangement_not_the_others_selection() {
        let mut grid = Grid::default();
        let both: [&[&str]; 2] = [&["a", "b", "c"], &["x", "y"]];
        let mut exec = Execution::default();
        run(&mut grid, &mut exec, &both);
        assert_eq!(grid.lay_out(None, TableSelection::None), TableSelection::None);
        let first = arrange(grid.columns.clone(), &[Arrange::Pin(2), Arrange::Hide(0)]);
        grid.columns = first.clone();
        assert!(grid.show(&mut exec, 1));
        assert_eq!(grid.lay_out(None, TableSelection::Cell(0, 0)), TableSelection::None);
        assert_eq!(grid.columns, Columns::all(2));
        let second = arrange(grid.columns.clone(), &[Arrange::Hide(0)]);
        grid.columns = second.clone();
        assert!(grid.show(&mut exec, 0));
        assert_eq!(grid.lay_out(None, TableSelection::Cell(0, 0)), TableSelection::None);
        assert_eq!(grid.columns, first);
        // Run again: both are still arranged, and the first keeps its selection.
        run(&mut grid, &mut exec, &both);
        assert_eq!(grid.lay_out(None, TableSelection::Cell(3, 1)), TableSelection::Cell(3, 1));
        assert_eq!(grid.columns, first);
        assert!(grid.show(&mut exec, 1));
        grid.lay_out(None, TableSelection::None);
        assert_eq!(grid.columns, second);
    }

    #[test]
    fn a_rerun_keeps_the_selection_of_a_later_result() {
        let (mut grid, mut exec) = (Grid::default(), Execution::default());
        run(&mut grid, &mut exec, &[&["a"], &["b", "c"]]);
        open(&mut grid, &mut exec, 1);
        run(&mut grid, &mut exec, &[&["a"], &["b", "c"]]);
        assert_eq!(grid.lay_out(None, TableSelection::Cell(4, 1)), TableSelection::None, "the first result had none");
        assert!(grid.show(&mut exec, 1));
        assert_eq!(grid.lay_out(None, TableSelection::None), TableSelection::Cell(4, 1));
        assert!(grid.show(&mut exec, 0));
        assert_eq!(grid.lay_out(None, TableSelection::Cell(4, 1)), TableSelection::None, "only once");
    }

    #[test]
    fn rows_a_shorter_result_lacks_are_forgotten() {
        let mut rs = ResultSet::new(names(&["a"]), vec![]);
        let mut chunk = Chunk::new(1);
        (0..3).for_each(|_| chunk.push(Some("1")));
        rs.append(chunk);
        let mut grid = Grid { rs: Arc::new(rs), ..Grid::default() };
        let mut after = |selection, anchor, range: Option<RangeInclusive<usize>>| {
            (grid.anchor, grid.range) = (anchor, range.map(|rows| (rows, 0..=0)));
            (grid.forget_missing_rows(selection), grid.anchor, grid.range.take().map(|r| r.0))
        };
        let cell = |row| TableSelection::Cell(row, 0);
        assert_eq!(after(cell(2), Some((0, 0)), Some(0..=2)), (true, Some((0, 0)), Some(0..=2)), "all there");
        assert_eq!(after(cell(3), Some((3, 0)), None), (false, None, None));
        assert_eq!(after(cell(0), Some((9, 0)), Some(0..=9)), (true, Some((0, 0)), None), "extended from a row that never came");
        assert_eq!(after(TableSelection::Row(3), None, None), (false, None, None));
        assert_eq!(after(TableSelection::Column(0), None, None), (true, None, None));
    }

    #[test]
    fn a_rerun_keeps_the_selection_on_its_column() {
        let (mut grid, mut exec) = (Grid::default(), Execution::default());
        run(&mut grid, &mut exec, &[&["id", "name", "id"]]);
        grid.lay_out(None, TableSelection::None);
        // The second id, though other columns came before it.
        run(&mut grid, &mut exec, &[&["name", "id", "note", "id"]]);
        assert_eq!(grid.lay_out(None, TableSelection::Cell(0, 2)), TableSelection::Cell(0, 3));
        run(&mut grid, &mut exec, &[&["name", "id"]]);
        assert_eq!(grid.lay_out(None, TableSelection::Cell(0, 3)), TableSelection::None);
        // A browsed table's layout changed in another tab.
        run(&mut grid, &mut exec, &[&["name", "id"]]);
        assert_eq!(grid.lay_out(Some(&layout(&["id"], &[])), TableSelection::Column(0)), TableSelection::Column(1));
    }
}
