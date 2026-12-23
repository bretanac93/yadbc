//! Finding text in the result the grid shows, without running anything again:
//! Cmd/Ctrl+F in the grid opens a bar above it.
//!
//! The rows are read in slices on a background thread. A slice holds the blocks
//! of rows it reads, never the `ResultSet`: rows still arriving are appended
//! to that, and it would have to be copied first.

use std::time::Instant;

use yadbc_core::Chunk;
use yadbc_core::find::Needle;

use super::*;

/// How long a slice reads before its matches are shown. It's also about how long
/// a search that was replaced keeps its thread.
const SLICE: Duration = Duration::from_millis(16);

/// Blocks handed to a slice, more than one gets through.
const SLICE_CHUNKS: usize = 64;

/// Matches kept, 16 bytes each. A search with more is too broad to step through.
const MAX_HITS: usize = 1_000_000;

/// A cell as the grid shows it: (row, place in `Columns`), ordered as one reads.
type Cell = (usize, usize);

/// A search of the grid's result and what it has found so far.
pub(super) struct Search {
    /// `None` until something is typed.
    needle: Option<Needle>,
    /// Where each of the result's columns is shown; `None` for one that isn't, or
    /// that is masked: a match would tell what's in it.
    places: Arc<[Option<usize>]>,
    /// The result's first block, which tells it from another; set once a slice
    /// is handed out, not when it comes back.
    first: Option<Arc<Chunk>>,
    /// Blocks read, and the rows in them.
    chunks: usize,
    rows: usize,
    /// Cells whose loaded value matches, in order. Staged edits aren't in it,
    /// see [`Matches`].
    hits: Vec<Cell>,
    /// Go to the first match from here on, once it's known.
    seek: Option<Cell>,
}

/// Blocks to read in the background.
struct Slice {
    needle: Needle,
    places: Arc<[Option<usize>]>,
    chunks: Vec<Arc<Chunk>>,
    /// The row the first block starts at.
    row: usize,
    /// How many more matches may be kept.
    room: usize,
}

struct Scanned {
    /// The first of the blocks read.
    from: Option<Arc<Chunk>>,
    chunks: usize,
    rows: usize,
    hits: Vec<Cell>,
}

impl Slice {
    /// Reads blocks until `budget` is spent; at least one.
    fn scan(self, budget: Duration) -> Scanned {
        let started = Instant::now();
        let mut out = Scanned { from: self.chunks.first().cloned(), chunks: 0, rows: 0, hits: vec![] };
        for chunk in &self.chunks {
            let (row, found) = (self.row + out.rows, out.hits.len());
            chunk.find(&self.needle, |r, col| {
                if let Some(place) = self.places.get(col).copied().flatten() {
                    out.hits.push((row + r, place));
                }
            });
            // Found by result column, which needn't be the order shown.
            out.hits[found..].sort_unstable();
            out.chunks += 1;
            out.rows += chunk.rows();
            if out.hits.len() >= self.room || started.elapsed() >= budget {
                break;
            }
        }
        out.hits.truncate(self.room);
        out
    }
}

fn places(grid: &Grid) -> Arc<[Option<usize>]> {
    let mut places = vec![None; grid.rs.columns.len()];
    for place in 0..grid.columns.len() {
        if let Some(col) = grid.columns.at(place).filter(|&c| !grid.rs.is_masked(c))
            && let Some(slot) = places.get_mut(col)
        {
            *slot = Some(place);
        }
    }
    places.into()
}

impl Search {
    fn new(needle: Option<Needle>, grid: &Grid, seek: Option<Cell>) -> Self {
        Self { needle, places: places(grid), first: None, chunks: 0, rows: 0, hits: vec![], seek }
    }

    /// Whether what was found still holds for `grid`: the same result, maybe with
    /// more rows since, and the same columns in the same places.
    fn holds(&self, grid: &Grid) -> bool {
        let same = match (&self.first, grid.rs.chunks().first()) {
            (None, _) => true,
            (Some(ours), Some(first)) => Arc::ptr_eq(ours, first),
            (Some(_), None) => false,
        };
        same && self.places == places(grid)
    }

    fn is_full(&self) -> bool {
        self.hits.len() >= MAX_HITS
    }

    /// Whether there are blocks left to read.
    fn has_more(&self, rs: &ResultSet) -> bool {
        self.needle.is_some() && !self.is_full() && self.chunks < rs.chunks().len()
    }

    /// The next blocks to read; `None` when there's nothing more to look at.
    fn slice(&mut self, rs: &ResultSet) -> Option<Slice> {
        let needle = self.needle.clone().filter(|_| self.has_more(rs))?;
        // The grid may have another result by the time the slice is read.
        self.first = rs.chunks().first().cloned();
        let chunks = rs.chunks().iter().skip(self.chunks).take(SLICE_CHUNKS).cloned().collect();
        Some(Slice { needle, places: self.places.clone(), chunks, row: self.rows, room: MAX_HITS - self.hits.len() })
    }

    /// Takes in what a slice found; false if `grid` has another result or other
    /// columns since it was handed out, or it isn't the next one.
    fn add(&mut self, scanned: Scanned, grid: &Grid) -> bool {
        let next = grid.rs.chunks().get(self.chunks);
        if !self.holds(grid) || !scanned.from.as_ref().zip(next).is_some_and(|(a, b)| Arc::ptr_eq(a, b)) {
            return false;
        }
        self.chunks += scanned.chunks;
        self.rows += scanned.rows;
        self.hits.extend(scanned.hits);
        true
    }

    fn matches(&self, grid: &Grid) -> Matches<'_> {
        let (mut stale, mut staged) = (vec![], vec![]);
        if let Some(needle) = &self.needle {
            let place = |col: usize| self.places.get(col).copied().flatten();
            let matches = |v: &Option<String>| v.as_ref().is_some_and(|v| needle.is_in(v));
            for (&(row, col), value) in &grid.changes.edits {
                let Some(cell) = place(col).map(|p| (row, p)) else { continue };
                if self.hits.binary_search(&cell).is_ok() {
                    stale.push(cell);
                }
                if matches(value) {
                    staged.push(cell);
                }
            }
            for (i, values) in grid.changes.added.iter().enumerate() {
                let found = values.iter().enumerate().filter(|(_, v)| v.as_ref().is_some_and(matches));
                staged.extend(found.filter_map(|(col, _)| Some((grid.rs.rows() + i, place(col)?))));
            }
        }
        stale.sort_unstable();
        staged.sort_unstable();
        Matches { hits: &self.hits, stale, staged }
    }
}

impl Grid {
    /// Whether the open search matches what this cell shows.
    pub(super) fn is_found(&self, row: usize, place: usize) -> bool {
        let Some(search) = &self.search else { return false };
        let (Some(needle), Some(col)) = (&search.needle, self.columns.at(place)) else { return false };
        if row >= self.rs.rows() || self.changes.edits.contains_key(&(row, col)) {
            return !self.rs.is_masked(col) && self.value(row, col).flatten().is_some_and(|v| needle.is_in(v));
        }
        search.hits.binary_search(&(row, place)).is_ok()
    }
}

/// The matches as the grid shows them: an edited cell counts by its staged
/// value, and new rows count too. Worked out when needed, as there are few edits.
struct Matches<'a> {
    hits: &'a [Cell],
    /// Those of `hits` edited since.
    stale: Vec<Cell>,
    /// Edited and new cells that match.
    staged: Vec<Cell>,
}

impl Matches<'_> {
    fn count(&self) -> usize {
        self.hits.len() - self.stale.len() + self.staged.len()
    }

    /// Which match `cell` is, from 1, if it's one.
    fn position(&self, cell: Cell) -> Option<usize> {
        let is_stale = self.stale.binary_search(&cell).is_ok();
        let found = self.staged.binary_search(&cell).is_ok() || (!is_stale && self.hits.binary_search(&cell).is_ok());
        let before = |cells: &[Cell]| cells.partition_point(|c| *c < cell);
        found.then(|| before(self.hits) - before(&self.stale) + before(&self.staged) + 1)
    }

    /// The first match at `cell` or after it.
    fn from(&self, cell: Cell) -> Option<Cell> {
        let rest = |cells: &[Cell]| cells.partition_point(|c| *c < cell);
        let hit = self.hits[rest(self.hits)..].iter().find(|c| self.stale.binary_search(c).is_err());
        hit.into_iter().chain(self.staged.get(rest(&self.staged))).min().copied()
    }

    /// The last match before `cell`.
    fn before(&self, cell: Cell) -> Option<Cell> {
        let rest = |cells: &[Cell]| cells.partition_point(|c| *c < cell);
        let hit = self.hits[..rest(self.hits)].iter().rev().find(|c| self.stale.binary_search(c).is_err());
        hit.into_iter().chain(self.staged[..rest(&self.staged)].last()).max().copied()
    }

    /// The match to go to from the cell `selected`; without one, from where the
    /// rows in view start, at `top`.
    fn next(&self, selected: Option<Cell>, top: usize, back: bool) -> Option<Cell> {
        match selected {
            Some(cell) => self.step(cell, back),
            None if back => self.step((top, 0), true),
            None => self.from((top, 0)).or_else(|| self.from((0, 0))),
        }
    }

    /// The match after `cell`, or before it, going around at the ends.
    fn step(&self, cell: Cell, back: bool) -> Option<Cell> {
        if back {
            self.before(cell).or_else(|| self.before((usize::MAX, usize::MAX)))
        } else {
            self.from((cell.0, cell.1 + 1)).or_else(|| self.from((0, 0)))
        }
    }
}

/// How much of the result the grid has.
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Whole,
    /// More rows are on the server, or were when it was stopped.
    Loaded,
    /// One page of a table.
    Page,
}

/// What the bar says about the matches. `full`: it stopped at [`MAX_HITS`], which
/// `count` doesn't tell, as staged edits change it. `rows`: those searched.
fn summary(count: usize, position: Option<usize>, searching: bool, full: bool, scope: Scope, rows: usize) -> String {
    let total = format!("{}{}", fmt_count(count as u64), if full { "+" } else { "" });
    let mut out = match (count, position) {
        (0, _) if searching => return "Searching…".into(),
        (0, _) => "No matches".into(),
        (1, None) => "1 match".into(),
        (_, None) => format!("{total} matches"),
        (_, Some(n)) => format!("{} of {total}", fmt_count(n as u64)),
    };
    let rows = fmt_count(rows as u64);
    match scope {
        _ if searching => out.push_str(" · searching…"),
        // It stopped there, whatever else is loaded.
        _ if full => out.push_str(&format!(" in the first {rows} rows")),
        Scope::Loaded => out.push_str(&format!(" · only the {rows} loaded rows searched")),
        Scope::Page => out.push_str(" · only this page searched"),
        Scope::Whole => {}
    }
    out
}

/// The open search bar.
pub(super) struct SearchBar {
    input: Entity<InputState>,
    /// The whole bar's, its buttons included.
    focus: FocusHandle,
    /// Reading rows now; dropping it stops that.
    scan: Option<Task<()>>,
    _subscriptions: [Subscription; 2],
}

impl QueryView {
    /// Cmd/Ctrl+F in the grid: opens the search bar, or goes back to it.
    pub(super) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search results"));
            let typed = cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
                InputEvent::Change => this.search_changed(cx),
                InputEvent::PressEnter { shift, .. } => this.next_match(*shift, cx),
                _ => {}
            });
            // More rows, or columns moved or hidden.
            let grid = cx.observe(&self.table, |this, _, cx| this.follow_search(cx));
            self.search = Some(SearchBar { input, focus: cx.focus_handle(), scan: None, _subscriptions: [typed, grid] });
        }
        if let Some(bar) = &self.search {
            bar.input.update(cx, |i, cx| {
                i.focus(window, cx);
                i.select_all_from_edit_menu(window, cx);
            });
        }
        cx.notify();
    }

    /// Closes the bar and goes back to the grid; false if it wasn't open.
    pub(super) fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.search.take().is_none() {
            return false;
        }
        self.table.update(cx, |t, _| t.delegate_mut().search = None);
        self.table.focus_handle(cx).focus(window, cx);
        cx.notify();
        true
    }

    /// Whether the bar has the focus, so that Esc is meant for it.
    pub(super) fn is_searching(&self, window: &Window, cx: &App) -> bool {
        self.search.as_ref().is_some_and(|bar| bar.focus.contains_focused(window, cx))
    }

    fn search_changed(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = &mut self.search else { return };
        bar.scan = None;
        let needle = Needle::new(&bar.input.read(cx).value());
        self.table.update(cx, |t, _| {
            // From the selected cell, so typing on stays at a match that still fits.
            let from = t.selected_cell().unwrap_or((t.visible_range().rows().start, 0));
            let grid = t.delegate_mut();
            grid.search = Some(Search::new(needle, grid, Some(from)));
        });
        self.follow_search(cx);
        cx.notify();
    }

    /// Reads the rows not searched yet, from the start if the grid has another
    /// result or other columns now. Call when either may have changed.
    pub(super) fn follow_search(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = &mut self.search else { return };
        let grid = self.table.read(cx).delegate();
        let Some(search) = &grid.search else { return };
        if !search.holds(grid) {
            bar.scan = None;
            self.table.update(cx, |t, _| {
                let grid = t.delegate_mut();
                let needle = grid.search.take().and_then(|s| s.needle);
                // Nobody typed, so the grid stays where it is.
                grid.search = Some(Search::new(needle, grid, None));
            });
            cx.notify();
        }
        if bar.scan.is_some() {
            return; // it takes in what arrives meanwhile
        }
        let grid = self.table.read(cx).delegate();
        if !grid.search.as_ref().is_some_and(|s| s.has_more(&grid.rs)) {
            return self.seek(true, cx);
        }
        let scan = cx.spawn(async move |this, cx| {
            while let Ok(Some(slice)) = this.update(cx, |this, cx| this.next_slice(cx)) {
                let scanned = cx.background_executor().spawn(async move { slice.scan(SLICE) }).await;
                let added = this.update(cx, |this, cx| {
                    let added = this.table.update(cx, |t, _| {
                        let grid = t.delegate_mut();
                        let Some(mut search) = grid.search.take() else { return false };
                        let added = search.add(scanned, grid);
                        grid.search = Some(search);
                        added
                    });
                    if added {
                        this.seek(false, cx);
                    } else {
                        // Starts over, in a task that replaces this one.
                        if let Some(bar) = &mut this.search {
                            bar.scan = None;
                        }
                        this.follow_search(cx);
                    }
                    cx.notify();
                    added
                });
                if !matches!(added, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.seek(true, cx);
                if let Some(bar) = &mut this.search {
                    bar.scan = None;
                }
                cx.notify();
            });
        });
        if let Some(bar) = &mut self.search {
            bar.scan = Some(scan);
        }
        cx.notify();
    }

    fn next_slice(&self, cx: &mut App) -> Option<Slice> {
        self.table.update(cx, |t, _| {
            let grid = t.delegate_mut();
            grid.search.as_mut()?.slice(&grid.rs)
        })
    }

    /// Goes to the match typing asked for, if it's known by now. `all`: every
    /// loaded row was read, so there's none further on and it goes around.
    fn seek(&mut self, all: bool, cx: &mut Context<Self>) {
        let grid = self.table.read(cx).delegate();
        let Some(search) = &grid.search else { return };
        let Some(from) = search.seek else { return };
        let matches = search.matches(grid);
        let cell = matches.from(from).or_else(|| matches.from((0, 0)).filter(|_| all));
        if cell.is_some() || all {
            self.table.update(cx, |t, _| {
                if let Some(search) = &mut t.delegate_mut().search {
                    search.seek = None;
                }
            });
        }
        if let Some(cell) = cell {
            self.go_to_match(cell, cx);
        }
    }

    /// Selects the next match, or the one before.
    fn next_match(&mut self, back: bool, cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        let grid = table.delegate();
        let Some(search) = &grid.search else { return };
        let matches = search.matches(grid);
        let cell = matches.next(table.selected_cell(), table.visible_range().rows().start, back);
        if let Some(cell) = cell {
            self.go_to_match(cell, cx);
        }
    }

    fn go_to_match(&mut self, (row, place): Cell, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            // Shift+Enter comes here with Shift held, which would select a range.
            (grid.anchor, grid.range) = (None, None);
            t.set_selected_cell(row, place, cx);
            // Centred, to show what's around it; a row in view stays where it is.
            t.vertical_scroll_handle.scroll_to_item(row, ScrollStrategy::Center);
            t.scroll_to_col(place, cx);
        });
        cx.notify();
    }

    /// The rows in the grid, against those there are.
    fn search_scope(&self, rows: usize) -> Scope {
        match &self.browsing {
            Some(b) if b.browse.page > 0 || rows >= Browse::PAGE_ROWS => Scope::Page,
            _ if self.exec.is_partial() => Scope::Loaded,
            _ => Scope::Whole,
        }
    }

    pub(super) fn render_search(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let bar = self.search.as_ref()?;
        let table = self.table.read(cx);
        let grid = table.delegate();
        let search = grid.search.as_ref().filter(|s| s.needle.is_some());
        let matches = search.map(|s| s.matches(grid));
        let none = matches.as_ref().is_none_or(|m| m.count() == 0);
        let text = search.zip(matches).map(|(search, matches)| {
            let position = table.selected_cell().and_then(|c| matches.position(c));
            summary(matches.count(), position, bar.scan.is_some(), search.is_full(), self.search_scope(grid.rs.rows()), search.rows)
        });
        let step = |id: &'static str, icon, label: &'static str, keys: &str, back| {
            Button::new(id)
                .xsmall()
                .ghost()
                .icon(icon)
                .accessibility_label(label)
                .tooltip(format!("{label} ({keys})"))
                .disabled(none)
                .on_click(cx.listener(move |this, _, _, cx| this.next_match(back, cx)))
        };
        Some(
            h_flex()
                .track_focus(&bar.focus)
                .gap_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(div().w(px(280.)).min_w(px(120.)).child(Input::new(&bar.input).small().aria_label("Search results")))
                .child(step("previous-match", IconName::ChevronUp, "Previous match", "Shift+Enter", true))
                .child(step("next-match", IconName::ChevronDown, "Next match", "Enter", false))
                .child(
                    div()
                        .id("search-summary")
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .children(text),
                )
                .child(
                    Button::new("close-search")
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .accessibility_label("Close search")
                        .tooltip("Close search (Esc)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_search(window, cx);
                        })),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use yadbc_core::Chunk;

    use super::{Arc, Cell, Columns, Duration, Grid, MAX_HITS, Needle, ResultSet, Scope, Search, Slice, summary};

    /// Blocks of two columns, `id` and `name`, `masked` or not.
    fn grid(blocks: &[&[(&str, Option<&str>)]], masked: Vec<bool>) -> Grid {
        let mut rs = ResultSet::new(vec!["id".into(), "name".into()], masked);
        blocks.iter().for_each(|rows| rs.append(block(rows)));
        Grid { rs: Arc::new(rs), columns: Columns::all(2), ..Grid::default() }
    }

    fn block(rows: &[(&str, Option<&str>)]) -> Chunk {
        let mut chunk = Chunk::new(2);
        for (id, name) in rows {
            chunk.push(Some(id));
            chunk.push(*name);
        }
        chunk
    }

    /// Searches `grid` for `text` as the view does, a block at a time.
    fn search(grid: &mut Grid, text: &str) -> Vec<Cell> {
        grid.search = Some(Search::new(Needle::new(text), grid, None));
        read(grid)
    }

    fn read(grid: &mut Grid) -> Vec<Cell> {
        let mut search = grid.search.take().unwrap();
        while let Some(slice) = search.slice(&grid.rs) {
            assert!(search.add(slice.scan(Duration::ZERO), grid));
        }
        let hits = search.hits.clone();
        grid.search = Some(search);
        hits
    }

    #[test]
    fn rows_that_arrive_later_are_searched_without_copying_the_result() {
        let mut grid = grid(&[&[("1", Some("ana")), ("2", None)], &[("3", Some("Ana"))]], vec![]);
        assert_eq!(search(&mut grid, "ana"), [(0, 1), (2, 1)]);
        let slice = Search::new(Needle::new("ana"), &grid, None).slice(&grid.rs).unwrap();
        // Would copy the blocks if a slice held the result.
        assert!(Arc::get_mut(&mut grid.rs).is_some(), "a slice being read doesn't share the result");
        Arc::make_mut(&mut grid.rs).append(block(&[("ana", Some("x"))]));
        assert!(grid.search.as_ref().unwrap().holds(&grid), "the same result, longer");
        assert_eq!(read(&mut grid), [(0, 1), (2, 1), (3, 0)]);
        assert_eq!(slice.scan(Duration::ZERO).chunks, 1, "out of time after a block");
    }

    #[test]
    fn matches_go_with_the_result_and_the_columns() {
        let rows: &[(&str, Option<&str>)] = &[("7", Some("7"))];
        let mut shown = grid(&[rows], vec![]);
        search(&mut shown, "7");
        // Another run of the same query, with the same rows.
        shown.rs = grid(&[rows], vec![]).rs;
        assert!(!shown.search.as_ref().unwrap().holds(&shown));
        search(&mut shown, "7");
        shown.rs = Arc::default();
        assert!(!shown.search.as_ref().unwrap().holds(&shown));

        let mut shown = grid(&[rows], vec![]);
        assert_eq!(search(&mut shown, "7"), [(0, 0), (0, 1)]);
        shown.columns = Columns::all(1);
        assert!(!shown.search.as_ref().unwrap().holds(&shown));
        assert_eq!(search(&mut shown, "7"), [(0, 0)], "a column that isn't shown isn't searched");
    }

    /// The first slice comes back after a result tab was switched, or a new run began.
    #[test]
    fn a_slice_of_another_result_is_never_added() {
        let first = || grid(&[&[("7", Some("7"))], &[("8", None)]], vec![]);
        for next in [grid(&[&[("1", Some("a"))], &[("7", None)]], vec![]), grid(&[], vec![])] {
            let mut shown = first();
            let mut search = Search::new(Needle::new("7"), &shown, None);
            let late = search.slice(&shown.rs).unwrap().scan(Duration::ZERO);
            shown.rs = next.rs;
            assert!(!search.holds(&shown), "known before the slice is back");
            assert!(!search.add(late, &shown));
            assert_eq!((search.hits.len(), search.chunks), (0, 0));
        }
        // Restarted for the new result, the old slice still isn't its own.
        let (old, new) = (first(), first());
        let late = Search::new(Needle::new("7"), &old, None).slice(&old.rs).unwrap().scan(Duration::ZERO);
        assert!(!Search::new(Needle::new("7"), &new, None).add(late, &new));
    }

    #[test]
    fn masked_values_and_nulls_never_match() {
        let mut grid = grid(&[&[("1", Some("secret")), ("2", None)]], vec![false, true]);
        grid.changes.add_row(2);
        grid.changes.set(&grid.rs, 2, 1, Some("secret".into()));
        for text in ["secret", "null", yadbc_core::mask::PLACEHOLDER] {
            assert_eq!(search(&mut grid, text), [], "{text}");
            assert_eq!(grid.search.as_ref().unwrap().matches(&grid).count(), 0, "{text}");
            assert!((0..3).all(|r| !grid.is_found(r, 1)), "{text}");
        }
    }

    #[test]
    fn staged_edits_match_as_shown() {
        let mut grid = grid(&[&[("1", Some("ana")), ("2", Some("bob")), ("3", Some("ana"))]], vec![]);
        grid.changes.set(&grid.rs, 0, 1, Some("eve".into()));
        grid.changes.set(&grid.rs, 1, 1, Some("Joana".into()));
        grid.changes.toggle_delete(&grid.rs, 2); // still shown, so still found
        grid.changes.add_row(2);
        grid.changes.set(&grid.rs, 3, 1, Some("ana 2".into()));
        search(&mut grid, "ana");
        let found = grid.search.as_ref().unwrap().matches(&grid);
        let cells = [(1, 1), (2, 1), (3, 1)];
        assert_eq!(found.count(), 3);
        assert_eq!(cells.map(|c| found.position(c)), [Some(1), Some(2), Some(3)]);
        assert_eq!((found.position((0, 1)), found.position((1, 0))), (None, None));
        for row in 0..4 {
            assert_eq!(grid.is_found(row, 1), row > 0, "row {row}");
        }
        // Forward from the edited cell and around; back from the first and around.
        assert_eq!([(0, 1), (1, 1), (2, 1), (3, 1)].map(|c| found.step(c, false)), [Some((1, 1)), Some((2, 1)), Some((3, 1)), Some((1, 1))]);
        assert_eq!([(1, 1), (3, 1), (2, 0)].map(|c| found.step(c, true)), [Some((3, 1)), Some((2, 1)), Some((1, 1))]);
        assert_eq!(found.from((2, 1)), Some((2, 1)), "typing on stays at a match");
        // Without a selected cell: from the first row in view, either way.
        assert_eq!([(0, false), (0, true), (2, false), (2, true)].map(|(top, back)| found.next(None, top, back)), [Some((1, 1)), Some((3, 1)), Some((2, 1)), Some((1, 1))]);
        assert_eq!(found.next(None, 9, false), Some((1, 1)));
        // Discarded, the loaded values count again.
        grid.changes.discard();
        assert_eq!(grid.search.as_ref().unwrap().matches(&grid).count(), 2);
        assert!(grid.is_found(0, 1));
    }

    #[test]
    fn a_broad_search_stops_at_the_limit() {
        let grid = grid(&[&[("a", Some("a")), ("a", Some("a"))], &[("a", None)]], vec![]);
        let slice = Slice { room: 3, ..Search::new(Needle::new("a"), &grid, None).slice(&grid.rs).unwrap() };
        let scanned = slice.scan(Duration::MAX);
        assert_eq!((scanned.hits, scanned.rows), (vec![(0, 0), (0, 1), (1, 0)], 2));
    }

    #[test]
    fn says_what_was_searched() {
        assert_eq!(summary(0, None, true, false, Scope::Whole, 0), "Searching…");
        assert_eq!(summary(0, None, false, false, Scope::Whole, 9), "No matches");
        assert_eq!(summary(1, None, false, false, Scope::Whole, 9), "1 match");
        assert_eq!(summary(1200, Some(3), true, false, Scope::Loaded, 9), "3 of 1,200 · searching…");
        assert_eq!(summary(0, None, false, false, Scope::Loaded, 50_000), "No matches · only the 50,000 loaded rows searched");
        assert_eq!(summary(2, Some(1), false, false, Scope::Page, 1000), "1 of 2 · only this page searched");
        assert_eq!(summary(MAX_HITS, None, false, true, Scope::Loaded, 40_960), "1,000,000+ matches in the first 40,960 rows");
        // An edit took one away; the rest still wasn't searched.
        assert_eq!(summary(MAX_HITS - 1, Some(5), false, true, Scope::Whole, 40_960), "5 of 999,999+ in the first 40,960 rows");
    }
}
