//! A connected session: SQL input, results grid, status bar.

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, RopeExt as _};
use gpui_kit::component::resizable::{h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableSelection, TableState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::connections::Session;
use yadbc_core::schema::Browse;
use yadbc_core::sql::statement_at;
use yadbc_core::{Event, Query, ResultSet};

use crate::completions::SqlCompletions;
use crate::schema_tree::{OpenTable, SchemaTree};

/// Cells longer than this are cut for display; shaping huge text every frame
/// is the easiest way to drop frames.
const MAX_CELL_CHARS: usize = 200;

/// Rows loaded before a query pauses for "Load more". The database waits,
/// holding the rest, because nothing reads the stream until then.
const ROW_CAP: usize = 50_000;

actions!(yadbc, [CopySelection]);

type OnSort = Rc<dyn Fn(String, ColumnSort, &mut Window, &mut App)>;

struct Grid {
    rs: ResultSet,
    widths: Vec<Pixels>,
    /// Header clicks sort on the server; only while browsing a table.
    sortable: bool,
    /// Sorted column name, and whether descending.
    sort: Option<(String, bool)>,
    on_sort: Option<OnSort>,
}

impl Grid {
    /// Estimate widths from the first rows instead of measuring every cell.
    fn fit_widths(&mut self) {
        let sample = self.rs.rows().min(200);
        self.widths = (0..self.rs.columns.len())
            .map(|c| {
                let longest = (0..sample)
                    .map(|r| self.rs.get(r, c).map_or(4, |s| s.chars().take(60).count()))
                    .chain([self.rs.columns[c].len() + 2])
                    .max()
                    .unwrap_or(8);
                // ponytail: assumes ~8.5px per char; measure with the text system if it looks off.
                px((longest as f32 * 8.5 + 24.).clamp(60., 420.))
            })
            .collect();
    }
}

impl TableDelegate for Grid {
    fn columns_count(&self, _: &App) -> usize {
        self.rs.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rs.rows()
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

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        match self.rs.get(row, col) {
            None => div().text_color(cx.theme().muted_foreground).child("NULL"),
            Some(s) => {
                let line = s.lines().next().unwrap_or("");
                let text: String = line.chars().take(MAX_CELL_CHARS).collect();
                div().child(text)
            }
        }
    }
}

/// Asks the shell to go back to the connections screen.
pub struct Back;

pub struct QueryView {
    session: Session,
    name: SharedString,
    editor: Entity<EditorState>,
    sidebar: Entity<SchemaTree>,
    table: Entity<TableState<Grid>>,
    query: Option<Query>,
    started: Instant,
    first_rows: Option<Duration>,
    /// Time taken, and rows returned (or affected, for a statement with no result).
    done: Option<(Duration, u64)>,
    error: Option<String>,
    /// Where in the editor's text the error points, if the database said.
    error_at: Option<usize>,
    /// Offset of the text that ran within the editor, to place errors.
    sql_start: usize,
    canceled: bool,
    /// Stopped reading at the row cap; the rest waits on the server.
    paused: bool,
    /// Run again once the paused query has stopped.
    run_after: Option<Run>,
    /// Browsing a table page by page, rather than running the editor's SQL.
    browse: Option<Browse>,
    filter: Entity<InputState>,
    /// The running statement changes the schema, so reload the sidebar after it.
    changes_schema: bool,
    _reader: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Back> for QueryView {}

#[derive(Clone, Copy)]
enum Run {
    /// The selection, else with `current` the statement under the cursor, else everything.
    Editor { current: bool },
    /// The page `browse` describes.
    Browse,
}

impl QueryView {
    pub fn new(session: Session, name: SharedString, sql: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sidebar = cx.new(|cx| SchemaTree::new(session.clone(), window, cx));
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .placeholder("SQL. Ctrl+Enter runs the statement under the cursor, Ctrl+Shift+Enter runs all.")
                .default_value(sql.clone().unwrap_or_default());
            state.lsp_mut().completion_provider = Some(Rc::new(SqlCompletions { sidebar: sidebar.downgrade() }));
            state
        });
        let run_on_ctrl_enter = cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { secondary: true, shift } => this.run(Run::Editor { current: !shift }, window, cx),
            // The underline would drift once the text changes.
            InputEvent::Change => this.clear_error_mark(cx),
            _ => {}
        });
        let open_table = cx.subscribe_in(&sidebar, window, |this, _, ev: &OpenTable, window, cx| {
            this.browse = Some(Browse::new(&ev.schema, &ev.table));
            this.filter.update(cx, |f, cx| f.set_value("", window, cx));
            this.run(Run::Browse, window, cx);
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("where …  (Enter applies)"));
        let apply_filter = cx.subscribe_in(&filter, window, |this, filter, event, window, cx| {
            let value = filter.read(cx).value().to_string();
            let Some(browse) = &mut this.browse else { return };
            // Enter applies; clearing the box applies right away.
            let apply = matches!(event, InputEvent::PressEnter { .. })
                || (matches!(event, InputEvent::Change) && value.is_empty() && !browse.filter.is_empty());
            if apply {
                (browse.filter, browse.page) = (value, 0);
                this.run(Run::Browse, window, cx);
            }
        });
        let weak = cx.entity().downgrade();
        let on_sort: OnSort = Rc::new(move |col, sort, window, cx| {
            let _ = weak.update(cx, |this, cx| this.sort_by(col, sort, window, cx));
        });
        let grid = Grid { rs: ResultSet::default(), widths: vec![], sortable: false, sort: None, on_sort: Some(on_sort) };
        let table = cx.new(|cx| TableState::new(grid, window, cx).cell_selectable(true).col_selectable(true));
        let mut this = Self {
            session,
            name,
            editor,
            sidebar,
            table,
            query: None,
            started: Instant::now(),
            first_rows: None,
            done: None,
            error: None,
            error_at: None,
            sql_start: 0,
            canceled: false,
            paused: false,
            run_after: None,
            browse: None,
            filter,
            changes_schema: false,
            _reader: None,
            _subscriptions: vec![run_on_ctrl_enter, open_table, apply_filter],
        };
        if sql.is_some() {
            this.run(Run::Editor { current: false }, window, cx);
        }
        this
    }

    fn running(&self) -> bool {
        self.query.is_some() && self.done.is_none() && self.error.is_none() && !self.canceled && !self.paused
    }

    fn run(&mut self, what: Run, window: &mut Window, cx: &mut Context<Self>) {
        if self.paused {
            // Stop the paused query first: a connection runs one query at a time.
            self.run_after = Some(what);
            self.cancel();
            self.read(None, window, cx);
            return;
        }
        if self.running() {
            return;
        }
        let browse = match what {
            Run::Browse => self.browse.clone(),
            Run::Editor { .. } => None,
        };
        let sql = match (what, &browse) {
            (Run::Browse, Some(b)) => {
                let sql = b.sql(&self.session);
                // Show what runs, so it can be tweaked and rerun by hand.
                self.editor.update(cx, |e, cx| e.set_value(sql.clone(), window, cx));
                self.sql_start = 0;
                sql
            }
            (Run::Browse, None) => return,
            (Run::Editor { current }, _) => {
                let editor = self.editor.read(cx);
                let text = editor.value();
                let selection = editor.selected_range();
                let range = if !selection.is_empty() {
                    Some(selection)
                } else if current {
                    statement_at(&text, editor.cursor())
                } else {
                    Some(0..text.len())
                };
                let range = range.unwrap_or_default();
                let sql = text[range.clone()].trim().to_string();
                if sql.is_empty() {
                    return;
                }
                self.sql_start = range.start + (text[range.clone()].len() - text[range].trim_start().len());
                sql
            }
        };
        self.browse = browse;
        self.editor.update(cx, |e, cx| e.dismiss_completion_overlay(cx));
        self.clear_error_mark(cx);
        self.changes_schema = changes_schema(&sql);
        self.query = Some(self.session.query(sql));
        self.started = Instant::now();
        (self.first_rows, self.done, self.error, self.error_at, self.canceled) = (None, None, None, None, false);
        let sort = self.browse.as_ref().and_then(|b| b.order.clone());
        let sortable = self.browse.is_some();
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            (grid.rs, grid.sortable, grid.sort) = (ResultSet::default(), sortable, sort);
            t.refresh(cx);
        });
        self.read(Some(ROW_CAP), window, cx);
    }

    /// Reads events until the query ends, or pauses once `limit` rows are loaded.
    fn read(&mut self, limit: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(events) = self.query.as_ref().map(|q| q.events.clone()) else { return };
        self.paused = false;
        // Replacing the task drops the previous reader, if any.
        self._reader = Some(cx.spawn_in(window, async move |this, cx| {
            while let Ok(ev) = events.recv().await {
                // Drain whatever else is queued so a burst becomes one update.
                let mut batch = vec![ev];
                while let Ok(ev) = events.try_recv() {
                    batch.push(ev);
                }
                let Ok(pause) = this.update(cx, |this, cx| {
                    this.apply(batch, cx);
                    let rows = this.table.read(cx).delegate().rs.rows();
                    this.paused = this.running() && limit.is_some_and(|l| rows >= l);
                    this.paused
                }) else {
                    return;
                };
                if pause {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(what) = this.run_after.take() {
                    this.run(what, window, cx);
                }
            });
        }));
        cx.notify();
    }

    fn load_more(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.table.read(cx).delegate().rs.rows();
        self.read((!all).then_some(rows + ROW_CAP), window, cx);
    }

    fn sort_by(&mut self, col: String, sort: ColumnSort, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browse) = &mut self.browse else { return };
        browse.order = match sort {
            ColumnSort::Default => None,
            ColumnSort::Ascending => Some((col, false)),
            ColumnSort::Descending => Some((col, true)),
        };
        browse.page = 0;
        self.run(Run::Browse, window, cx);
    }

    fn turn_page(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browse) = &mut self.browse else { return };
        browse.page = browse.page.saturating_add_signed(delta);
        self.run(Run::Browse, window, cx);
    }

    /// Ctrl+C in the grid: a cell's value, a row as tab-separated values, or a column, one value per line.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        let rs = &table.delegate().rs;
        let cell = |r, c| rs.get(r, c).unwrap_or("").to_string();
        let text = match table.selection() {
            TableSelection::Cell(r, c) => cell(r, c),
            TableSelection::Row(r) => (0..rs.columns.len()).map(|c| cell(r, c)).collect::<Vec<_>>().join("\t"),
            TableSelection::Column(c) => (0..rs.rows()).map(|r| cell(r, c)).collect::<Vec<_>>().join("\n"),
            TableSelection::None => return,
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    /// Underlines the word the error points at.
    fn mark_error(&mut self, at: usize, cx: &mut Context<Self>) {
        let message = self.error.clone().unwrap_or_default();
        self.editor.update(cx, |e, cx| {
            let text = e.text().clone();
            let at = at.min(text.len());
            let s = text.to_string();
            let end = s[at..].find(|c: char| !(c.is_alphanumeric() || c == '_')).map_or(s.len(), |n| at + n);
            let end = if end == at { s[at..].chars().next().map_or(at, |c| at + c.len_utf8()) } else { end };
            let range = text.offset_to_position(at)..text.offset_to_position(end);
            if let Some(d) = e.diagnostics_mut() {
                d.reset(&text);
                d.push(Diagnostic::new(range, message).with_severity(DiagnosticSeverity::Error));
            }
            cx.notify();
        });
    }

    fn clear_error_mark(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| {
            if let Some(d) = e.diagnostics_mut().filter(|d| !d.is_empty()) {
                d.clear();
                cx.notify();
            }
        });
    }

    fn go_to_error(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.error_at else { return };
        self.editor.update(cx, |e, cx| {
            let pos = e.text().offset_to_position(at);
            e.set_cursor_position(pos, window, cx);
        });
    }

    fn cancel(&mut self) {
        if let Some(q) = &self.query {
            q.cancel();
        }
    }

    fn apply(&mut self, batch: Vec<Event>, cx: &mut Context<Self>) {
        for ev in batch {
            match ev {
                Event::Columns(cols) => self.table.update(cx, |t, cx| {
                    let grid = t.delegate_mut();
                    grid.rs = ResultSet::new(cols);
                    grid.fit_widths(); // headers only for now; again once rows arrive
                    t.refresh(cx);
                }),
                Event::Rows(chunk) => {
                    let first = self.first_rows.is_none();
                    self.first_rows.get_or_insert(self.started.elapsed());
                    self.table.update(cx, |t, cx| {
                        let grid = t.delegate_mut();
                        grid.rs.append(chunk);
                        if first {
                            grid.fit_widths();
                            t.refresh(cx);
                        }
                        cx.notify();
                    });
                }
                Event::Done { elapsed, rows } => {
                    self.done = Some((elapsed, rows));
                    if self.changes_schema {
                        self.sidebar.update(cx, |s, cx| s.reload(cx));
                    }
                }
                Event::Error { message, at } => {
                    self.error = Some(message);
                    self.done = Some((self.started.elapsed(), 0));
                    self.error_at = at.map(|at| self.sql_start + at);
                    if let Some(at) = self.error_at {
                        self.mark_error(at, cx);
                    }
                }
                Event::Canceled => self.canceled = true,
            }
        }
        cx.notify();
    }

    fn status(&self, cx: &App) -> String {
        let rs = &self.table.read(cx).delegate().rs;
        let ms = |d: Option<Duration>| d.map_or("…".into(), |d| format!("{} ms", d.as_millis()));
        match &self.error {
            Some(_) => format!("Failed after {}", ms(self.done.map(|(d, _)| d))),
            None if self.query.is_none() => "Ready".into(),
            None if self.canceled => format!("Canceled · {} rows kept", fmt_count(rs.rows())),
            None if self.paused => format!(
                "First {} rows loaded, more available · first rows {} · cells {} MB",
                fmt_count(rs.rows()),
                ms(self.first_rows),
                rs.heap_bytes() / 1_048_576
            ),
            None if rs.columns.is_empty() && self.done.is_some() => {
                let (elapsed, affected) = self.done.unwrap();
                format!("Done in {} ms · {} rows affected", elapsed.as_millis(), fmt_count(affected as usize))
            }
            None => format!(
                "{} rows · first rows {} · total {} · cells {} MB · RSS {} MB",
                fmt_count(rs.rows()),
                ms(self.first_rows),
                ms(self.done.map(|(d, _)| d)),
                rs.heap_bytes() / 1_048_576,
                rss_mb().map_or("?".into(), |m| m.to_string()),
            ),
        }
    }
}

impl QueryView {
    /// Filter and page controls while browsing a table.
    fn render_browse_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let browse = self.browse.as_ref()?;
        let rows = self.table.read(cx).delegate().rs.rows();
        let first = browse.page * Browse::PAGE_ROWS;
        let finished = self.done.is_some() && self.error.is_none();
        let range = if rows == 0 { "No rows".to_string() } else {
            format!("Rows {}–{}", fmt_count(first + 1), fmt_count(first + rows))
        };
        Some(
            h_flex()
                .gap_2()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(div().flex_1().child(Input::new(&self.filter).small().cleanable(true).aria_label("Filter rows")))
                .child(
                    Button::new("prev-page")
                        .small()
                        .ghost()
                        .icon(IconName::ChevronLeft)
                        .accessibility_label("Previous page")
                        .disabled(browse.page == 0)
                        .on_click(cx.listener(|this, _, window, cx| this.turn_page(-1, window, cx))),
                )
                .child(div().text_color(cx.theme().muted_foreground).child(range))
                .child(
                    Button::new("next-page")
                        .small()
                        .ghost()
                        .icon(IconName::ChevronRight)
                        .accessibility_label("Next page")
                        // A full page probably means more; an exactly full last page shows an empty next one.
                        .disabled(!finished || rows < Browse::PAGE_ROWS)
                        .on_click(cx.listener(|this, _, window, cx| this.turn_page(1, window, cx))),
                ),
        )
    }

    fn render_error(&self, message: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let place = self.error_at.map(|at| {
            let pos = self.editor.read(cx).text().offset_to_position(at);
            format!("Line {}, column {}", pos.line + 1, pos.character + 1)
        });
        let mut lines = message.lines();
        v_flex()
            .id("error")
            .size_full()
            .overflow_y_scroll()
            .gap_2()
            .p_3()
            .child(div().text_color(cx.theme().danger).child(lines.next().unwrap_or("").to_string()))
            .children(lines.map(|l| div().child(l.to_string())))
            .children(place.map(|place| {
                h_flex()
                    .gap_2()
                    .text_color(cx.theme().muted_foreground)
                    .child(place)
                    .child(
                        Button::new("go-to-error")
                            .xsmall()
                            .label("Go to error")
                            .on_click(cx.listener(|this, _, window, cx| this.go_to_error(window, cx))),
                    )
            }))
    }
}

/// 50000 -> "50,000".
fn fmt_count(n: usize) -> String {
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

/// Whether `sql` may add, remove or rename tables or columns.
// ponytail: looks at the first word of each statement; good enough to keep the
// sidebar fresh, the Reload button covers the rest.
fn changes_schema(sql: &str) -> bool {
    sql.split(';').any(|stmt| {
        let word = stmt.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        matches!(word.as_str(), "create" | "drop" | "alter" | "truncate" | "comment" | "import")
    })
}

fn rss_mb() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096 / 1_048_576)
}

impl Render for QueryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running();
        let toolbar = h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                Button::new("back")
                    .ghost()
                    .small()
                    .icon(IconName::ArrowLeft)
                    .label("Connections")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Back))),
            )
            .child(div().flex_1().text_color(cx.theme().muted_foreground).child(self.name.clone()))
            .map(|bar| {
                if running {
                    bar.child(Button::new("cancel").small().label("Cancel").on_click(cx.listener(|this, _, _, _| this.cancel())))
                } else {
                    bar.child(
                        Button::new("run")
                            .primary()
                            .small()
                            .label("Run")
                            .on_click(cx.listener(|this, _, window, cx| this.run(Run::Editor { current: true }, window, cx))),
                    )
                }
            });
        let error = self.error.is_some();
        // Frame-time overlay for performance checks: YADBC_FPS=1.
        let fps = std::env::var_os("YADBC_FPS").is_some().then(|| gpui_fps::fps_monitor(window, cx));
        let main = v_flex()
            .size_full()
            .text_sm()
            // Esc cancels a running query; otherwise the editor gets it.
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" && this.running() {
                    this.cancel();
                    cx.stop_propagation();
                }
            }))
            .child(toolbar)
            .child(
                v_resizable("editor-results")
                    .child(
                        resizable_panel()
                            .size(px(200.))
                            .size_range(px(60.)..px(2000.))
                            .child(Editor::new(&self.editor).aria_label("SQL").size_full()),
                    )
                    .child(
                        v_flex()
                            .size_full()
                            .children(self.render_browse_bar(cx))
                            .child(match &self.error {
                                Some(message) => self.render_error(message, cx).into_any_element(),
                                None => div()
                                    .flex_1()
                                    .min_h_0()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .on_action(cx.listener(|this, _: &CopySelection, _, cx| this.copy(cx)))
                                    .child(DataTable::new(&self.table).stripe(true).bordered(true))
                                    .into_any_element(),
                            })
                            .into_any_element(),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_color(if error { cx.theme().danger } else { cx.theme().muted_foreground })
                    .child(div().flex_1().child(self.status(cx)))
                    .when(self.paused, |bar| {
                        bar.child(
                            Button::new("load-more")
                                .xsmall()
                                .label(format!("Load {} more", fmt_count(ROW_CAP)))
                                .on_click(cx.listener(|this, _, window, cx| this.load_more(false, window, cx))),
                        )
                        .child(
                            Button::new("load-all")
                                .xsmall()
                                .ghost()
                                .label("Load all")
                                .on_click(cx.listener(|this, _, window, cx| this.load_more(true, window, cx))),
                        )
                    }),
            )
            .children(fps);
        h_resizable("query-layout")
            .child(resizable_panel().size(px(280.)).size_range(px(160.)..px(600.)).child(self.sidebar.clone()))
            .child(main.into_any_element())
    }
}
