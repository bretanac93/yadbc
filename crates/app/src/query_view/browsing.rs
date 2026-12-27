//! Browsing a table page by page, rather than running the editor's SQL: the
//! state that exists only while a table is open, and its decisions.

use gpui_kit::component::input::EditorState;
use gpui_kit::component::table::ColumnSort;
use yadbc_core::layout::TableLayout;
use yadbc_core::schema::Browse;
use gpui_kit::{Entity, Pixels};
use yadbc_core::structure::Structure;

use super::Load;
use super::columns::Selected;
use super::review::Review;

/// One value, so none of it outlives the table it's about.
pub(super) struct Browsing {
    pub browse: Browse,
    /// The rows (0), the table's structure (1) or its SQL (2).
    pub view: usize,
    /// Its primary key columns; `None` when it can't be edited.
    pub pk: Option<Vec<String>>,
    pub structure: Load<Structure>,
    /// The structure's SQL, read-only.
    pub ddl: Option<Entity<EditorState>>,
    /// The row to scroll to and the selection to make once the page is in,
    /// when coming back to it.
    pub restore: Option<(usize, Selected)>,
    /// The SQL of the staged edits, while it's shown instead of the rows.
    pub review: Option<Review>,
    /// The table's layout while it isn't in the connection's file: there is none,
    /// or it couldn't be written.
    pub layout: Option<TableLayout>,
}

impl Browsing {
    pub fn new(schema: &str, table: &str, order: Option<(String, bool)>, view: usize) -> Self {
        let browse = Browse { order, ..Browse::new(schema, table) };
        Self { browse, view, pk: None, structure: Load::Idle, ddl: None, restore: None, review: None, layout: None }
    }

    /// Sorts by a column header's new state, from the first page. Returns the
    /// order to remember.
    pub fn sort(&mut self, col: String, sort: ColumnSort) -> Option<(String, bool)> {
        self.browse.order = match sort {
            ColumnSort::Default => None,
            ColumnSort::Ascending => Some((col, false)),
            ColumnSort::Descending => Some((col, true)),
        };
        self.browse.page = 0;
        self.start_at_top();
        self.browse.order.clone()
    }

    /// Moves `delta` pages on, or back if negative.
    pub fn turn_page(&mut self, delta: isize) {
        self.browse.page = self.browse.page.saturating_add_signed(delta);
        self.start_at_top();
    }

    /// Other rows are coming: they start at the first, not where the last ones
    /// were scrolled to. A reload of the same rows keeps its place instead.
    pub fn start_at_top(&mut self) {
        self.restore = Some((0, Selected::NONE));
    }

    /// Why `sql`, this page's query, can't run: the rows shown would be another
    /// query's, while edits and imports still go to this table.
    pub fn refusal(sql: &str, dialect: yadbc_core::Dialect) -> Option<&'static str> {
        (!yadbc_sql::is_one_select(sql, dialect))
            .then_some("Enter one condition. Run other SQL in the editor.")
    }

    /// Why the page's `rows` may not be all of the table's, if so.
    pub fn partial(&self, rows: usize) -> Option<String> {
        let filtered = !self.browse.filter.trim().is_empty();
        match (self.browse.page > 0 || rows >= Browse::PAGE_ROWS, filtered) {
            (true, _) => Some(format!("It's page {} of the table. Run its query without a limit to compare every row.", self.browse.page + 1)),
            (false, true) => Some("The table is filtered.".into()),
            (false, false) => None,
        }
    }

    /// Whether the filter box's new `value` runs: on Enter, or right away
    /// when it's cleared of a filter in use.
    pub fn filter_applies(&self, enter: bool, value: &str) -> bool {
        enter || (value.is_empty() && !self.browse.filter.is_empty())
    }
}

/// Where a table's layout is kept within its connection's file: one saved
/// connection reaches every database on its server.
pub(super) fn layout_key(database: Option<&str>, schema: &str, table: &str) -> String {
    let key = yadbc_core::layout::key(schema, table);
    database.map_or(key.clone(), |db| format!("{db}/{key}"))
}

/// The columns whose width the user changed, by name, to remember.
pub(super) fn changed_widths(old: &[Pixels], new: &[Pixels], columns: &[String]) -> Vec<(String, f32)> {
    new.iter()
        .enumerate()
        .filter(|(i, w)| old.get(*i) != Some(w))
        .filter_map(|(i, w)| Some((columns.get(i)?.clone(), f32::from(*w))))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_filter_never_shows_another_querys_rows() {
        let refused = |filter: &str| Browsing::refusal(&format!("select * from \"t\"\nwhere {filter}\n limit 1000"), yadbc_core::Dialect::POSTGRES).is_some();
        assert!(refused("id = 1; select * from other"));
        assert!(refused("1 = 1; insert into audit values ('again'); select 1"));
        assert!(refused("1 = 0 union all select * from other"));
        let refuses = |filter: &str, dialect| Browsing::refusal(&format!("select * from t\nwhere {filter}\n limit 1000"), dialect).is_some();
        let (lite, my) = (yadbc_core::Dialect::SQLITE, yadbc_core::Dialect::MYSQL);
        assert!(refuses("0 and exists(select 1 as [x(]) union all select 2", lite), "a name in brackets");
        assert!(!refuses("[union] = 1 and [a;b] = 2", lite));
        assert!(refuses("-1--1 union all select 2", my), "not a comment there");
        assert!(refuses("1 = 0 /*! union all select 2 */", my), "nor this");
        assert!(!refuses("name = 'it\\'s' -- union", my));
        for fine in ["id = 1", "name = 'a; b union c'", "id in (select 1 union select 2)", "id > 1 order by name", "id = 1 -- ; select 2"] {
            assert!(!refused(fine), "{fine}");
        }
    }

    use gpui_kit::px;

    use super::*;

    #[test]
    fn sorting_starts_over_and_filters_apply_on_enter_or_clear() {
        let mut b = Browsing::new("s", "t", None, 0);
        b.browse.page = 3;
        assert_eq!(b.sort("name".into(), ColumnSort::Descending), Some(("name".into(), true)));
        assert_eq!(b.browse.page, 0);
        assert_eq!(b.restore.take(), Some((0, Selected::NONE)), "from the top");
        assert_eq!(b.sort("name".into(), ColumnSort::Default), None);
        assert!(b.filter_applies(true, "a > 1"));
        assert!(!b.filter_applies(false, "a > 1"), "typing doesn't run");
        assert!(!b.filter_applies(false, ""), "nothing to clear");
        b.browse.filter = "a > 1".into();
        assert!(b.filter_applies(false, ""), "clearing runs");
    }

    #[test]
    fn another_page_starts_at_its_first_row() {
        let mut b = Browsing::new("s", "t", None, 0);
        for (delta, page) in [(1, 1), (1, 2), (-1, 1), (-1, 0), (-1, 0)] {
            b.turn_page(delta);
            assert_eq!((b.browse.page, b.restore.take()), (page, Some((0, Selected::NONE))));
        }
    }

    #[test]
    fn layouts_are_kept_per_database_and_changed_column() {
        assert_eq!(layout_key(Some("shop"), "public", "t"), format!("shop/{}", yadbc_core::layout::key("public", "t")));
        assert_eq!(layout_key(None, "main", "t"), yadbc_core::layout::key("main", "t"));
        let cols = ["a".to_string(), "b".to_string()];
        assert_eq!(changed_widths(&[px(10.), px(20.)], &[px(10.), px(25.)], &cols), vec![("b".to_string(), 25.)]);
        assert_eq!(changed_widths(&[], &[px(10.), px(5.), px(1.)], &cols).len(), 2, "no name, not kept");
    }
}
