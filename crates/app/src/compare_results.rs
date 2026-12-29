//! Comparing two results that are already loaded, from any tab of any open
//! connection. [`yadbc_core::compare`] decides what differs; this picks the
//! results and draws the differences. Shown over the screen, as Settings is.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::compare::{self, Change, Columns, Comparison, Row};
use yadbc_core::{ResultSet, fmt_count, row_count};

/// Back to whatever was showing.
pub struct Close;

/// A result to compare, as it was when the view opened.
#[derive(Clone)]
pub struct Source {
    /// Connection and database.
    pub place: String,
    /// The tab, and which of its results.
    pub name: String,
    pub rs: Arc<ResultSet>,
    /// Why it may be missing rows, if so.
    pub partial: Option<String>,
    /// The primary key of the table it's from, when it's browsed.
    pub primary: Vec<String>,
}

/// A result in the pickers, by its place in the list.
#[derive(Clone)]
struct Choice {
    index: usize,
    title: SharedString,
}

impl SearchableListItem for Choice {
    type Value = usize;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &usize {
        &self.index
    }
}

/// Cells longer than this are cut for display, as in the results grid.
const MAX_CELL_CHARS: usize = 200;

type Picker = Entity<SelectState<Vec<Choice>>>;

pub struct CompareResults {
    focus: FocusHandle,
    sources: Vec<Source>,
    /// The results compared, as indexes of `sources`.
    before: usize,
    after: usize,
    pick_before: Picker,
    pick_after: Picker,
    columns: Columns,
    /// The pairs of `columns` that identify a row.
    keys: Vec<usize>,
    notes: Vec<String>,
    /// `None` while comparing, and without a key to compare by.
    found: Option<Arc<Comparison>>,
    counts: [usize; Change::ALL.len()],
    /// Kinds of difference left out of the table.
    hidden: HashSet<Change>,
    table: Entity<TableState<Differences>>,
    /// Comparing, or copying: dropping it stops it.
    work: Option<Work>,
    copied: Option<SharedString>,
    _subscriptions: [Subscription; 2],
}

struct Work {
    stop: Arc<AtomicBool>,
    copying: bool,
    _task: Task<()>,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl EventEmitter<Close> for CompareResults {}

impl Focusable for CompareResults {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The results to start with: the `current` one and the one most like it, by
/// the columns they share, preferring another connection's.
fn suggest(sources: &[Source], current: usize) -> (usize, usize) {
    let like = |i: usize| {
        let shared = compare::columns(&sources[current].rs, &sources[i].rs).pairs.len();
        (shared, sources[i].place != sources[current].place)
    };
    // The first of equals: `max_by_key` alone would take the last.
    let other = (0..sources.len()).rev().filter(|i| *i != current).max_by_key(|i| like(*i));
    (current, other.unwrap_or(current))
}

// A join can return several columns with the same name.
fn swapped_keys(old: &Columns, keys: &[usize], new: &Columns) -> Vec<usize> {
    keys.iter().filter_map(|&k| new.pairs.iter().position(|p| p.before == old.pairs[k].after)).collect()
}

impl CompareResults {
    /// `current`: the result on screen, in `sources`, which has at least one.
    pub fn new(sources: Vec<Source>, current: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (before, after) = suggest(&sources, current);
        let choices: Vec<Choice> = sources
            .iter()
            .enumerate()
            .map(|(index, s)| Choice { index, title: format!("{} · {} ({})", s.place, s.name, row_count(s.rs.rows() as u64)).into() })
            .collect();
        let mut picker = |at: usize| cx.new(|cx| SelectState::new(choices.clone(), Some(IndexPath::new(at)), window, cx));
        let (pick_before, pick_after) = (picker(before), picker(after));
        let table = cx.new(|cx| TableState::new(Differences::default(), window, cx).cell_selectable(true));
        let subscriptions = [
            cx.subscribe_in(&pick_before, window, |this, _, ev: &SelectEvent<Vec<Choice>>, _, cx| {
                let SelectEvent::Confirm(Some(i)) = ev else { return };
                this.before = *i;
                this.pair(cx);
            }),
            cx.subscribe_in(&pick_after, window, |this, _, ev: &SelectEvent<Vec<Choice>>, _, cx| {
                let SelectEvent::Confirm(Some(i)) = ev else { return };
                this.after = *i;
                this.pair(cx);
            }),
        ];
        let mut this = Self {
            focus: cx.focus_handle(),
            sources,
            before,
            after,
            pick_before,
            pick_after,
            columns: Columns::default(),
            keys: vec![],
            notes: vec![],
            found: None,
            counts: Default::default(),
            hidden: HashSet::new(),
            table,
            work: None,
            copied: None,
            _subscriptions: subscriptions,
        };
        this.pair(cx);
        this
    }

    fn swap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        std::mem::swap(&mut self.before, &mut self.after);
        for (picker, at) in [(&self.pick_before, self.before), (&self.pick_after, self.after)] {
            picker.update(cx, |p, cx| p.set_selected_value(&at, window, cx));
        }
        let columns = compare::columns(&self.sources[self.before].rs, &self.sources[self.after].rs);
        self.keys = swapped_keys(&self.columns, &self.keys, &columns);
        self.set_columns(columns, cx);
    }

    fn pair(&mut self, cx: &mut Context<Self>) {
        let (before, after) = (&self.sources[self.before], &self.sources[self.after]);
        let primary = if before.primary.is_empty() { &after.primary } else { &before.primary };
        let columns = compare::columns(&before.rs, &after.rs);
        self.keys = compare::suggest_key(&columns, primary);
        self.set_columns(columns, cx);
    }

    fn set_columns(&mut self, mut columns: Columns, cx: &mut Context<Self>) {
        // Use the same names in the key picker, grid and clipboard.
        let names = yadbc_core::export::unique(&columns.pairs.iter().map(|p| p.name.as_str()).collect::<Vec<_>>());
        for (pair, name) in columns.pairs.iter_mut().zip(names) {
            pair.name = name;
        }
        self.columns = columns;
        self.notes = notes(&self.sources[self.before], &self.sources[self.after], &self.columns);
        self.hidden.clear();
        self.compare(cx);
    }

    fn toggle_key(&mut self, pair: usize, cx: &mut Context<Self>) {
        match self.keys.iter().position(|k| *k == pair) {
            Some(at) => drop(self.keys.remove(at)),
            None => self.keys.push(pair),
        }
        self.keys.sort_unstable();
        self.compare(cx);
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        (self.found, self.work, self.copied) = (None, None, None);
        self.show_rows(cx);
        if self.keys.is_empty() || self.before == self.after {
            return;
        }
        let (before, after) = (self.sources[self.before].rs.clone(), self.sources[self.after].rs.clone());
        let (columns, keys) = (self.columns.clone(), self.keys.clone());
        self.start(
            false,
            move |stop| compare::compare(&before, &after, &columns, &keys, stop),
            |this, found, cx| {
                this.found = found.map(Arc::new);
                this.show_rows(cx);
            },
            cx,
        );
    }

    /// Runs `work` in the background, in place of any under way.
    fn start<T: Send + 'static>(
        &mut self,
        copying: bool,
        work: impl FnOnce(&AtomicBool) -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let stop = Arc::<AtomicBool>::default();
        let stopped = stop.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { work(&stopped) }).await;
            let _ = this.update(cx, |this, cx| {
                this.work = None;
                done(this, result, cx);
                cx.notify();
            });
        });
        self.work = Some(Work { stop, copying, _task: task });
        cx.notify();
    }

    /// Fills the table with the kinds of difference that show.
    fn show_rows(&mut self, cx: &mut Context<Self>) {
        let rows = match &self.found {
            Some(found) => {
                self.counts = Change::ALL.map(|c| found.count(c));
                found.rows.iter().filter(|r| !self.hidden.contains(&r.change())).copied().collect()
            }
            None => vec![],
        };
        let differences = Differences::new(
            self.sources[self.before].rs.clone(),
            self.sources[self.after].rs.clone(),
            self.columns.clone(),
            &self.keys,
            rows,
        );
        self.table.update(cx, |t, cx| {
            t.clear_selection(cx);
            *t.delegate_mut() = differences;
            t.refresh(cx);
        });
        cx.notify();
    }

    fn toggle_shown(&mut self, change: Change, cx: &mut Context<Self>) {
        if !self.hidden.remove(&change) {
            self.hidden.insert(change);
        }
        self.copied = None;
        self.show_rows(cx);
    }

    /// Copies the differences that show, as text for a spreadsheet.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let d = self.table.read(cx).delegate();
        let (before, after, columns, rows) = (d.before.clone(), d.after.clone(), d.columns.clone(), d.rows.clone());
        let count = rows.len();
        self.start(
            true,
            move |_| compare::tsv(&before, &after, &columns, rows.iter().copied()),
            move |this, text, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                this.copied = Some(format!("Copied {}", differences(count)).into());
            },
            cx,
        );
    }

    fn render_pickers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let side = |label: &'static str, picker: &Picker| {
            h_flex()
                .flex_1()
                .min_w(px(260.))
                .gap_2()
                .child(div().flex_shrink_0().w(px(44.)).text_color(muted).child(label))
                .child(div().flex_1().min_w_0().child(Select::new(picker).small().accessibility_label(label)))
        };
        h_flex()
            .flex_wrap()
            .gap_2()
            .child(side("Before", &self.pick_before))
            .child(
                Button::new("swap-results")
                    .ghost()
                    .small()
                    .icon(IconName::Replace)
                    .accessibility_label("Swap before and after")
                    .tooltip("Swap before and after")
                    .on_click(cx.listener(|this, _, window, cx| this.swap(window, cx))),
            )
            .child(side("After", &self.pick_after))
    }

    /// The columns that identify a row, to change.
    fn render_keys(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let names: Vec<&str> = self.keys.iter().map(|k| self.columns.pairs[*k].name.as_str()).collect();
        let label = if names.is_empty() { "Choose columns".to_string() } else { names.join(", ") };
        let pairs: Vec<(usize, SharedString, bool)> =
            self.columns.pairs.iter().enumerate().filter(|(_, p)| !p.masked).map(|(i, p)| (i, p.name.clone().into(), self.keys.contains(&i))).collect();
        let view = cx.entity().downgrade();
        h_flex()
            .gap_2()
            .child(div().flex_shrink_0().text_color(cx.theme().muted_foreground).child("Match rows by"))
            .child(Button::new("match-by").small().max_w(px(420.)).label(label).disabled(pairs.is_empty()).dropdown_caret(true).dropdown_menu(move |menu, _, _| {
                pairs.iter().fold(menu.scrollable(true).max_h(px(360.)), |menu, (pair, name, chosen)| {
                    let (view, pair) = (view.clone(), *pair);
                    menu.item(PopupMenuItem::new(name.clone()).checked(*chosen).on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.toggle_key(pair, cx));
                    }))
                })
            }))
    }

    fn render_counts(&self, same: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = self.table.read(cx).delegate().rows.len();
        let copying = self.work.as_ref().is_some_and(|w| w.copying);
        h_flex()
            .flex_wrap()
            .gap_1()
            .children(Change::ALL.into_iter().zip(self.counts).filter(|(_, n)| *n > 0).map(|(change, n)| {
                let hidden = self.hidden.contains(&change);
                Button::new(change.label())
                    .small()
                    .ghost()
                    .selected(!hidden)
                    .label(format!("{} {}", change.label(), fmt_count(n as u64)))
                    .tooltip(match (hidden, change) {
                        (true, _) => "Show these rows",
                        (false, Change::Repeated) => "Duplicate keys prevent matching these rows. Click to hide them.",
                        (false, _) => "Hide these rows",
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_shown(change, cx)))
            }))
            .child(div().px_2().text_color(cx.theme().muted_foreground).child(format!("{} unchanged", row_count(same as u64))))
            .child(div().flex_1())
            .children(self.copied.clone().map(|text| div().text_color(cx.theme().muted_foreground).child(text)))
            .child(
                Button::new("copy-differences")
                    .small()
                    .label("Copy differences")
                    .tooltip("Copy the rows shown as tab-separated text")
                    .loading(copying)
                    .disabled(shown == 0 || copying)
                    .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
            )
    }
}

/// "1 difference", "3 differences".
fn differences(n: usize) -> String {
    format!("{} {}", fmt_count(n as u64), if n == 1 { "difference" } else { "differences" })
}

/// What to know before trusting the comparison, rows that may be missing first.
fn notes(before: &Source, after: &Source, columns: &Columns) -> Vec<String> {
    let partial: Vec<String> = [("Before", before), ("After", after)]
        .into_iter()
        .filter_map(|(side, s)| s.partial.as_ref().map(|why| format!("{side} may be missing rows. {why}")))
        .collect();
    let explained = (!partial.is_empty()).then(|| "Unloaded rows can appear as additions or removals.".to_string());
    partial.into_iter().chain(explained).chain(compare::notes(&before.rs, &after.rs, columns, ("Before", "After"))).collect()
}

impl Render for CompareResults {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, warning) = (theme.border, theme.muted_foreground, theme.warning);
        let message = |text: &'static str| Some(div().p_3().text_color(muted).child(text).into_any_element());
        let comparing = self.work.as_ref().is_some_and(|w| !w.copying);
        let has_key = self.columns.pairs.iter().any(|p| !p.masked);
        let instead = match &self.found {
            _ if self.sources.len() < 2 => message("Run another query in a new tab to compare results."),
            _ if self.before == self.after => message("Choose two different results."),
            _ if self.columns.pairs.is_empty() => message("These results have no columns in common."),
            _ if !has_key => message("All shared columns are masked. Choose results with an unmasked key."),
            _ if self.keys.is_empty() => message("Choose the columns that identify a row."),
            _ if comparing => message("Comparing…"),
            None => message("Comparing…"),
            Some(found) if found.rows.is_empty() => message("No differences."),
            Some(_) if self.table.read(cx).delegate().rows.is_empty() => message("All differences are hidden."),
            Some(_) => None,
        };
        let body = instead.unwrap_or_else(|| crate::fonts::table(&self.table, cx).into_any_element());
        v_flex()
            .size_full()
            .text_sm()
            .track_focus(&self.focus)
            .key_context("CompareResults")
            .on_key_down(cx.listener(|_, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    cx.emit(Close);
                    cx.stop_propagation();
                }
            }))
            // The grid binds Escape and copying for itself.
            .on_action(cx.listener(|_, _: &crate::query_view::StopFromGrid, _, cx| cx.emit(Close)))
            .on_action(cx.listener(|this, _: &crate::query_view::CopySelection, _, cx| {
                if let Some(text) = this.table.read(cx).selected_cell().and_then(|(r, c)| this.table.read(cx).delegate().text(r, c)) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }))
            .child(crate::tool_header("Compare results", cx.listener(|_, _, _, cx| cx.emit(Close)), cx))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(border)
                    .child(self.render_pickers(cx))
                    .when(self.before != self.after, |bar| bar
                        .when(has_key, |bar| bar.child(self.render_keys(cx)))
                        .when(!self.notes.is_empty(), |bar| bar.child(
                            v_flex().id("compare-notes").max_h(px(96.)).overflow_y_scroll().children(self.notes.iter().enumerate().map(|(i, note)| {
                                div().id(("compare-note", i)).test_support().flex_shrink_0().text_xs().text_color(warning).child(note.clone())
                            })),
                        )))
                    .children(self.found.as_ref().map(|found| found.same).map(|same| self.render_counts(same, cx))),
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// The differences in a table: what happened to each row, then its columns, the
/// key's first.
#[derive(Default)]
struct Differences {
    before: Arc<ResultSet>,
    after: Arc<ResultSet>,
    columns: Columns,
    /// The pairs in the order they show.
    order: Vec<usize>,
    widths: Vec<f32>,
    rows: Arc<[Row]>,
}

/// What a cell shows.
#[derive(Debug, PartialEq)]
enum Cell<'a> {
    /// The value on one side, or on both.
    One(Option<&'a str>),
    Changed(Option<&'a str>, Option<&'a str>),
}

impl Differences {
    fn new(before: Arc<ResultSet>, after: Arc<ResultSet>, columns: Columns, keys: &[usize], rows: Vec<Row>) -> Self {
        let mut order = keys.to_vec();
        order.extend((0..columns.pairs.len()).filter(|i| !keys.contains(i)));
        let mut this = Self { before, after, columns, order, widths: vec![], rows: rows.into() };
        this.widths = (0..this.order.len())
            .map(|place| {
                let name = this.columns.pairs[this.order[place]].name.chars().count();
                let cells = (0..this.rows.len().min(200)).map(|r| this.text(r, place + 1).map_or(4, |t| t.chars().take(60).count()));
                (cells.chain([name]).max().unwrap_or(8) as f32 * 8.5 + 24.).clamp(60., 420.)
            })
            .collect();
        this
    }

    fn cell(&self, row: usize, place: usize) -> Option<Cell<'_>> {
        let pair = &self.columns.pairs[*self.order.get(place)?];
        Some(match self.rows.get(row)?.sides() {
            (Some(b), Some(a)) if compare::differs(&self.before, &self.after, b, a, pair) => Cell::Changed(self.before.get(b, pair.before), self.after.get(a, pair.after)),
            (Some(b), _) => Cell::One(visible(&self.before, b, pair.before, pair.masked)),
            (None, Some(a)) => Cell::One(visible(&self.after, a, pair.after, pair.masked)),
            (None, None) => return None,
        })
    }

    /// The table's cell as text; column 0 says what happened to the row.
    fn text(&self, row: usize, col: usize) -> Option<String> {
        let Some(place) = col.checked_sub(1) else { return Some(what(*self.rows.get(row)?).into()) };
        let one = |v: Option<&str>| v.unwrap_or("NULL").to_string();
        Some(match self.cell(row, place)? {
            Cell::One(v) => one(v),
            Cell::Changed(b, a) => format!("{} → {}", one(b), one(a)),
        })
    }
}

/// A value as it may be shown: hidden in one result is hidden in both.
fn visible(rs: &ResultSet, row: usize, col: usize, masked: bool) -> Option<&str> {
    rs.get(row, col).map(|v| if masked { yadbc_core::mask::PLACEHOLDER } else { v })
}

fn what(row: Row) -> &'static str {
    match row {
        Row::RepeatedBefore(_) => "Repeated (Before)",
        Row::RepeatedAfter(_) => "Repeated (After)",
        row => row.change().label(),
    }
}

/// A value's first line, cut to what a cell can show.
fn line(value: Option<&str>) -> String {
    value.map_or("NULL".into(), |v| v.lines().next().unwrap_or("").chars().take(MAX_CELL_CHARS).collect())
}

impl TableDelegate for Differences {
    fn columns_count(&self, _: &App) -> usize {
        self.order.len() + 1
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, ix: usize, cx: &App) -> Column {
        let scale = crate::fonts::table_size(cx) / 12.;
        match ix.checked_sub(1) {
            None => Column::new("change", "Change").width(px(150. * scale)).movable(false).fixed_left(),
            Some(place) => Column::new(SharedString::from(format!("{ix}")), self.columns.pairs[self.order[place]].name.clone()).width(px(self.widths[place] * scale)).movable(false),
        }
    }

    fn cell_label(&self, row: usize, col: usize, _: &App) -> Option<SharedString> {
        self.text(row, col).map(|t| t.chars().take(2 * MAX_CELL_CHARS).collect::<String>().into())
    }

    fn render_td(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let theme = cx.theme();
        let Some(change) = self.rows.get(row).copied() else { return div() };
        let color = match change.change() {
            Change::Added => theme.success,
            Change::Removed => theme.danger,
            Change::Changed | Change::Repeated => theme.warning,
        };
        let Some(place) = col.checked_sub(1) else { return div().text_color(color).child(what(change)) };
        match self.cell(row, place) {
            Some(Cell::Changed(before, after)) => div().w_full().bg(color.opacity(0.12)).child(
                h_flex()
                    .gap_1p5()
                    .child(div().line_through().text_color(theme.muted_foreground).child(line(before)))
                    .child(div().text_color(theme.muted_foreground).child("→"))
                    .child(div().child(line(after))),
            ),
            Some(Cell::One(value)) => div()
                .w_full()
                .when(value.is_none(), |d| d.text_color(theme.muted_foreground))
                .when(matches!(change.change(), Change::Added | Change::Removed), |d| d.bg(color.opacity(0.10)))
                .child(line(value)),
            None => div(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, Differences, ResultSet, Row, Source, compare, notes, suggest};
    use yadbc_core::Chunk;

    fn source(place: &str, columns: &[&str], rows: &[&[&str]]) -> Source {
        let mut rs = ResultSet::new(columns.iter().map(|c| c.to_string()).collect(), columns.iter().map(|c| *c == "secret").collect());
        let mut chunk = Chunk::new(columns.len());
        rows.iter().flat_map(|r| r.iter()).for_each(|v| chunk.push(Some(v)));
        rs.append(chunk);
        Source { place: place.into(), name: "Query 1".into(), rs: Arc::new(rs), partial: None, primary: vec![] }
    }

    #[test]
    fn starts_with_the_most_alike_result_of_another_connection() {
        let users = &["id", "name"][..];
        let sources = [source("staging", users, &[]), source("staging", users, &[]), source("production", &["total"], &[]), source("production", users, &[]), source("local", users, &[])];
        assert_eq!(suggest(&sources, 0), (0, 3));
        assert_eq!(suggest(&sources[..3], 1), (1, 0));
        assert_eq!(suggest(&sources[..1], 0), (0, 0));
    }

    #[test]
    fn swapping_keeps_the_selected_duplicate_column_or_no_key() {
        let a = source("a", &["id", "id", "name"], &[]);
        let b = source("b", &["name", "id", "id"], &[]);
        let old = compare::columns(&a.rs, &b.rs);
        let new = compare::columns(&b.rs, &a.rs);
        assert_eq!(super::swapped_keys(&old, &[1, 2], &new), [2, 0]);
        assert!(super::swapped_keys(&old, &[], &new).is_empty());
    }

    #[test]
    fn shows_the_key_first_and_never_a_masked_value() {
        let before = source("a", &["name", "secret", "id"], &[&["Ana", "s1", "1"], &["Bo", "s2", "2"]]);
        let after = source("b", &["name", "secret", "id"], &[&["Anna", "s3", "1"]]);
        let columns = compare::columns(&before.rs, &after.rs);
        let d = Differences::new(before.rs, after.rs, columns, &[2], vec![Row::Changed(0, 0), Row::Removed(1)]);
        let row = |r| (0..4).map(|c| d.text(r, c).unwrap()).collect::<Vec<_>>();
        assert_eq!(row(0), ["Changed", "1", "Ana → Anna", yadbc_core::mask::PLACEHOLDER]);
        assert_eq!(row(1), ["Removed", "2", "Bo", yadbc_core::mask::PLACEHOLDER]);
        assert_eq!(d.text(2, 0), None);
    }

    #[test]
    fn says_first_that_rows_may_be_missing() {
        let before = source("a", &["id", "old"], &[]);
        let after = Source { partial: Some("One page of a table.".into()), ..source("b", &["id"], &[]) };
        let notes = notes(&before, &after, &compare::columns(&before.rs, &after.rs));
        assert_eq!(notes, ["After may be missing rows. One page of a table.", "Unloaded rows can appear as additions or removals.", "Only in Before, not compared: old."]);
    }
}
