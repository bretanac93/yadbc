//! A connected session: SQL input, results grid, status bar.

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::resizable::{h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::connections::Session;
use yadbc_core::schema::select_rows;
use yadbc_core::sql::statement_at;
use yadbc_core::{Event, Query, ResultSet};

use crate::completions::SqlCompletions;
use crate::schema_tree::{OpenTable, SchemaTree};

/// Cells longer than this are cut for display; shaping huge text every frame
/// is the easiest way to drop frames.
const MAX_CELL_CHARS: usize = 200;

struct Grid {
    rs: ResultSet,
    widths: Vec<Pixels>,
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
        Column::new(SharedString::from(format!("{ix}")), name).width(width)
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
    canceled: bool,
    /// The running statement changes the schema, so reload the sidebar after it.
    changes_schema: bool,
    _reader: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Back> for QueryView {}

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
        let run_on_ctrl_enter = cx.subscribe_in(&editor, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { secondary: true, shift } = event {
                this.run(!shift, window, cx);
            }
        });
        let open_table = cx.subscribe_in(&sidebar, window, |this, _, ev: &OpenTable, window, cx| {
            let sql = select_rows(&this.session, &ev.schema, &ev.table, 1000);
            this.editor.update(cx, |e, cx| e.set_value(sql, window, cx));
            this.run(false, window, cx);
        });
        let grid = Grid { rs: ResultSet::default(), widths: vec![] };
        let table = cx.new(|cx| TableState::new(grid, window, cx));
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
            canceled: false,
            changes_schema: false,
            _reader: None,
            _subscriptions: vec![run_on_ctrl_enter, open_table],
        };
        if sql.is_some() {
            this.run(false, window, cx);
        }
        this
    }

    fn running(&self) -> bool {
        self.query.is_some() && self.done.is_none() && self.error.is_none() && !self.canceled
    }

    /// Runs the selection, or with `current` the statement under the cursor,
    /// otherwise the whole editor.
    fn run(&mut self, current: bool, _: &mut Window, cx: &mut Context<Self>) {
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
        let sql = range.map_or("", |r| text[r].trim()).to_string();
        if sql.is_empty() || self.running() {
            return;
        }
        self.changes_schema = changes_schema(&sql);
        let query = self.session.query(sql);
        let events = query.events.clone();
        self.query = Some(query);
        self.started = Instant::now();
        (self.first_rows, self.done, self.error, self.canceled) = (None, None, None, false);
        self.table.update(cx, |t, cx| {
            t.delegate_mut().rs = ResultSet::default();
            t.refresh(cx);
        });
        // Replacing the task drops the previous reader, if any.
        self._reader = Some(cx.spawn(async move |this, cx| {
            while let Ok(ev) = events.recv().await {
                // Drain whatever else is queued so a burst becomes one update.
                let mut batch = vec![ev];
                while let Ok(ev) = events.try_recv() {
                    batch.push(ev);
                }
                if this.update(cx, |this, cx| this.apply(batch, cx)).is_err() {
                    break;
                }
            }
        }));
        cx.notify();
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
                Event::Error(e) => self.error = Some(e),
                Event::Canceled => self.canceled = true,
            }
        }
        cx.notify();
    }

    fn status(&self, cx: &App) -> String {
        let rs = &self.table.read(cx).delegate().rs;
        let ms = |d: Option<Duration>| d.map_or("…".into(), |d| format!("{} ms", d.as_millis()));
        match &self.error {
            Some(e) => format!("Error: {e}"),
            None if self.query.is_none() => "Ready".into(),
            None if self.canceled => format!("Canceled · {} rows kept", rs.rows()),
            None if rs.columns.is_empty() && self.done.is_some() => {
                let (elapsed, affected) = self.done.unwrap();
                format!("Done in {} ms · {affected} rows affected", elapsed.as_millis())
            }
            None => format!(
                "{} rows · first rows {} · total {} · cells {} MB · RSS {} MB",
                rs.rows(),
                ms(self.first_rows),
                ms(self.done.map(|(d, _)| d)),
                rs.heap_bytes() / 1_048_576,
                rss_mb().map_or("?".into(), |m| m.to_string()),
            ),
        }
    }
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
                            .on_click(cx.listener(|this, _, window, cx| this.run(true, window, cx))),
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
                        div()
                            .size_full()
                            .font_family(cx.theme().mono_font_family.clone())
                            .child(DataTable::new(&self.table).stripe(true).bordered(true))
                            .into_any_element(),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .text_color(if error { cx.theme().danger } else { cx.theme().muted_foreground })
                    .child(self.status(cx)),
            )
            .children(fps);
        h_resizable("query-layout")
            .child(resizable_panel().size(px(280.)).size_range(px(160.)..px(600.)).child(self.sidebar.clone()))
            .child(main.into_any_element())
    }
}
