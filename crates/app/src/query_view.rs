//! A connected session: SQL input, results grid, status bar.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, RopeExt as _};
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableSelection, TableState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::connections::Session;
use yadbc_core::edit::change_sql;
use yadbc_core::history::{self, Entry};
use yadbc_core::schema::{Browse, TableKind};
use std::collections::BTreeMap;

use yadbc_core::sql::{Bound, bind, parameters, statement_at};
use yadbc_core::{Event, Query, ResultSet};

use crate::changes::Changes;
use crate::history_panel::Recorder;
use crate::completions::SqlCompletions;
use crate::schema_tree::SchemaTree;

/// Cells longer than this are cut for display; shaping huge text every frame
/// is the easiest way to drop frames.
const MAX_CELL_CHARS: usize = 200;

/// Rows loaded before a query pauses for "Load more". The database waits,
/// holding the rest, because nothing reads the stream until then.
const ROW_CAP: usize = 50_000;

actions!(yadbc, [CopySelection]);

type OnSort = Rc<dyn Fn(String, ColumnSort, &mut Window, &mut App)>;

struct Grid {
    /// Shared with an export in progress, so it needn't copy the rows.
    rs: Arc<ResultSet>,
    widths: Vec<Pixels>,
    /// Header clicks sort on the server; only while browsing a table.
    sortable: bool,
    /// Sorted column name, and whether descending.
    sort: Option<(String, bool)>,
    on_sort: Option<OnSort>,
    /// Edits waiting for Save; only while browsing a table with a primary key.
    changes: Changes,
    /// The cell being edited in place, and its input.
    editing: Option<(usize, usize, Entity<InputState>)>,
}

impl Grid {
    /// What a cell shows, staged edits included. `None` means "default" (a new row's untouched cell).
    fn value(&self, row: usize, col: usize) -> Option<Option<&str>> {
        self.changes.value(&self.rs, row, col)
    }

    /// A row index from the selection, whether a row or a cell is selected.
    fn selected_row(selection: TableSelection) -> Option<usize> {
        match selection {
            TableSelection::Row(r) | TableSelection::Cell(r, _) => Some(r),
            _ => None,
        }
    }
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
            return div().child(Input::new(input).xsmall().aria_label("Cell value"));
        }
        let theme = cx.theme();
        let new_row = row >= self.rs.rows();
        let edited = new_row || self.changes.edits.contains_key(&(row, col));
        let cell = match self.value(row, col) {
            None => div().text_color(theme.muted_foreground).child("DEFAULT"),
            Some(None) => div().text_color(theme.muted_foreground).child("NULL"),
            Some(Some(s)) => {
                let line = s.lines().next().unwrap_or("");
                div().child(line.chars().take(MAX_CELL_CHARS).collect::<String>())
            }
        };
        if self.changes.deleted.contains(&row) {
            cell.w_full().line_through().text_color(theme.danger)
        } else if edited {
            cell.w_full().bg(if new_row { theme.success } else { theme.warning }.opacity(0.18))
        } else {
            cell
        }
    }
}

/// Values for `:name` parameters, shared by a connection's tabs and kept on disk.
pub struct ParamStore {
    /// `None` keeps them in memory only.
    path: Option<PathBuf>,
    values: BTreeMap<String, String>,
}

impl ParamStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let values = path.as_deref().map(yadbc_core::params::load).unwrap_or_default();
        Self { path, values }
    }

    fn get(&self, name: &str) -> Option<String> {
        self.values.get(name).filter(|v| !v.trim().is_empty()).cloned()
    }

    fn set(&mut self, name: &str, value: String) {
        if self.values.get(name) == Some(&value) {
            return;
        }
        self.values.insert(name.to_string(), value);
        // ponytail: rewrites the small file on each keystroke; debounce if it ever shows.
        if let Some(path) = &self.path
            && let Err(e) = yadbc_core::params::save(path, &self.values)
        {
            eprintln!("couldn't save parameter values: {e}");
        }
    }
}

pub enum TabEvent {
    /// A finished query went into the history.
    Recorded,
    /// The tab's script was written to disk.
    Saved,
}

/// How long typing pauses before the script is written.
const AUTOSAVE_AFTER: Duration = Duration::from_millis(500);

pub struct QueryView {
    session: Session,
    recorder: Option<Recorder>,
    params: Entity<ParamStore>,
    /// Inputs for the `:name` parameters of the last SQL run from the editor.
    param_inputs: Vec<(String, Entity<InputState>)>,
    _param_subscriptions: Vec<Subscription>,
    /// How the running SQL was bound, to map error positions back.
    bound: Option<Bound>,
    /// Enter in a parameter input runs this again.
    last_run: Run,
    /// The scratch file this tab's SQL is kept in, and what it holds now.
    script: Option<(PathBuf, String)>,
    _autosave: Option<Task<()>>,
    _export: Option<Task<()>>,
    /// The editor SQL being run, to record once it ends; browsing isn't recorded.
    ran: Option<String>,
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
    /// Primary key columns of the browsed table; `None` when it can't be edited.
    pk: Option<Vec<String>>,
    /// A message for the status bar from the last action: `Err` shows in red.
    notice: Option<Result<String, String>>,
    _edit: Option<Subscription>,
    _saving: Option<Task<()>>,
    /// The running statement changes the schema, so reload the sidebar after it.
    changes_schema: bool,
    _reader: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}


#[derive(Clone, Copy)]
enum Run {
    /// The selection, else with `current` the statement under the cursor, else everything.
    Editor { current: bool },
    /// The page `browse` describes.
    Browse,
}

impl EventEmitter<TabEvent> for QueryView {}

impl QueryView {
    /// `sidebar` is shared by the workspace's tabs: completions and primary keys come from it.
    pub fn new(
        session: Session,
        sidebar: Entity<SchemaTree>,
        name: SharedString,
        recorder: Option<Recorder>,
        params: Entity<ParamStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .placeholder("SQL. Ctrl+Enter runs the statement under the cursor, Ctrl+Shift+Enter runs all.")
                ;
            state.lsp_mut().completion_provider = Some(Rc::new(SqlCompletions { sidebar: sidebar.downgrade() }));
            state
        });
        let run_on_ctrl_enter = cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { secondary: true, shift } => this.run(Run::Editor { current: !shift }, window, cx),
            // The underline would drift once the text changes.
            InputEvent::Change => {
                this.clear_error_mark(cx);
                this.autosave(cx);
            }
            _ => {}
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
        let grid = Grid {
            rs: Arc::default(),
            widths: vec![],
            sortable: false,
            sort: None,
            on_sort: Some(on_sort),
            changes: Changes::default(),
            editing: None,
        };
        let table = cx.new(|cx| TableState::new(grid, window, cx).cell_selectable(true).col_selectable(true));
        let edit_on_double_click = cx.subscribe_in(&table, window, |this, _, ev: &TableEvent, window, cx| {
            if let TableEvent::DoubleClickedCell(row, col) = ev {
                this.start_edit(*row, *col, window, cx);
            }
        });
        Self {
            session,
            recorder,
            params,
            param_inputs: vec![],
            _param_subscriptions: vec![],
            bound: None,
            last_run: Run::Editor { current: true },
            script: None,
            _autosave: None,
            _export: None,
            ran: None,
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
            pk: None,
            notice: None,
            _edit: None,
            _saving: None,
            changes_schema: false,
            _reader: None,
            _subscriptions: vec![
                run_on_ctrl_enter,
                apply_filter,
                edit_on_double_click,
                // Whatever typing hasn't been written yet, when the tab closes or the app quits.
                cx.on_release(|this, cx| {
                    this.save_script(cx);
                }),
                cx.on_app_quit(|this, cx| {
                    this.save_script(cx);
                    async {}
                }),
            ],
        }
    }

    /// Puts `sql` in the editor and runs all of it.
    pub fn run_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.set_sql(sql, window, cx);
        self.run(Run::Editor { current: false }, window, cx);
    }

    pub fn set_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.set_value(sql, window, cx));
    }

    /// Keeps this tab's SQL in `path`, which holds `text` now.
    pub fn attach_script(&mut self, path: PathBuf, text: String, cx: &mut Context<Self>) {
        self.name = yadbc_core::scripts::name(&path).into();
        self.script = Some((path, text));
        cx.notify();
    }

    /// Stops writing to the script, as when it's about to be deleted.
    pub fn detach_script(&mut self) -> Option<PathBuf> {
        self._autosave = None;
        self.script.take().map(|(p, _)| p)
    }

    pub fn script(&self) -> Option<&Path> {
        self.script.as_ref().map(|(p, _)| p.as_path())
    }

    pub fn sql(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    fn autosave(&mut self, cx: &mut Context<Self>) {
        if self.script.is_none() {
            return;
        }
        self._autosave = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_AFTER).await;
            let _ = this.update(cx, |this, cx| {
                if this.save_script(cx) {
                    cx.emit(TabEvent::Saved);
                }
            });
        }));
    }

    /// Writes the script if the text changed; true if it wrote.
    // ponytail: a synchronous write on the UI thread; scripts are small. Move to a background task if that shows up.
    pub fn save_script(&mut self, cx: &mut App) -> bool {
        let text = self.editor.read(cx).value().to_string();
        let Some((path, saved)) = &mut self.script else { return false };
        if *saved == text {
            return false;
        }
        match std::fs::write(&*path, &text) {
            Ok(()) => {
                *saved = text;
                true
            }
            Err(e) => {
                self.notice = Some(Err(format!("Couldn't save {}: {e}", path.display())));
                false
            }
        }
    }

    /// Fills in `:name` parameters from the shared values, showing an input for each.
    /// `None` when one has no value yet: its input gets the focus instead.
    fn bind_parameters(&mut self, sql: String, browsing: bool, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        self.bound = None;
        if browsing {
            self.param_inputs.clear();
            return Some(sql);
        }
        let mut names: Vec<String> = vec![];
        for (_, name) in parameters(&sql) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if !self.param_inputs.iter().map(|(n, _)| n).eq(names.iter()) {
            self.make_param_inputs(names, window, cx);
        }
        if self.param_inputs.is_empty() {
            return Some(sql);
        }
        let store = self.params.read(cx);
        match bind(&sql, |name| store.get(name)) {
            Ok(bound) => {
                let sql = bound.sql.clone();
                self.bound = Some(bound);
                Some(sql)
            }
            Err(missing) => {
                let list = missing.iter().map(|n| format!(":{n}")).collect::<Vec<_>>().join(", ");
                self.notice = Some(Err(format!("Give {list} a value, then run again.")));
                if let Some((_, input)) = self.param_inputs.iter().find(|(n, _)| *n == missing[0]) {
                    input.update(cx, |i, cx| i.focus(window, cx));
                }
                cx.notify();
                None
            }
        }
    }

    fn make_param_inputs(&mut self, names: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        self._param_subscriptions.clear();
        self.param_inputs = names
            .into_iter()
            .map(|name| {
                let value = self.params.read(cx).values.get(&name).cloned().unwrap_or_default();
                let input = cx.new(|cx| InputState::new(window, cx).placeholder("text, 42, null, (expression)").default_value(value));
                let key = name.clone();
                self._param_subscriptions.push(cx.subscribe_in(&input, window, move |this, input, ev, window, cx| match ev {
                    InputEvent::Change => {
                        let value = input.read(cx).value().to_string();
                        this.params.update(cx, |p, _| p.set(&key, value));
                    }
                    InputEvent::PressEnter { .. } => this.run(this.last_run, window, cx),
                    _ => {}
                }));
                (name, input)
            })
            .collect();
    }

    /// Writes the query that just ended to the history.
    fn record(&mut self, rows: Option<u64>, error: Option<String>, cx: &mut Context<Self>) {
        let (Some(recorder), Some(sql)) = (&self.recorder, self.ran.take()) else { return };
        let elapsed = self.done.map_or_else(|| self.started.elapsed(), |(d, _)| d);
        let ran_at = history::now().saturating_sub(elapsed.as_secs());
        recorder.record(&Entry { sql, ran_at, elapsed, rows, error });
        cx.emit(TabEvent::Recorded);
    }

    pub fn open_table(&mut self, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(cx) {
            return;
        }
        self.browse = Some(Browse::new(schema, table));
        self.name = table.to_string().into();
        self.filter.update(cx, |f, cx| f.set_value("", window, cx));
        self.run(Run::Browse, window, cx);
    }

    pub fn browses(&self, schema: &str, table: &str) -> bool {
        self.browse.as_ref().is_some_and(|b| b.schema == schema && b.table == table)
    }

    pub fn title(&self) -> SharedString {
        self.name.clone()
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut App) {
        self.editor.update(cx, |e, cx| e.focus(window, cx));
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
        if self.running() || self.unsaved(cx) {
            return;
        }
        self.notice = None;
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
        self.last_run = what;
        self.editor.update(cx, |e, cx| e.dismiss_completion_overlay(cx));
        let sql = match self.bind_parameters(sql, browse.is_some(), window, cx) {
            Some(sql) => sql,
            None => return,
        };
        self.ran = browse.is_none().then(|| sql.clone());
        self.browse = browse;
        self.editor.update(cx, |e, cx| e.dismiss_completion_overlay(cx));
        self.clear_error_mark(cx);
        self.changes_schema = changes_schema(&sql);
        self.query = Some(self.session.query(sql));
        self.started = Instant::now();
        (self.first_rows, self.done, self.error, self.error_at, self.canceled) = (None, None, None, None, false);
        let sort = self.browse.as_ref().and_then(|b| b.order.clone());
        let sortable = self.browse.is_some();
        self.pk = self.browse.as_ref().and_then(|b| self.primary_key(&b.schema, &b.table, cx));
        self._edit = None;
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            (grid.rs, grid.sortable, grid.sort) = (Arc::default(), sortable, sort);
            (grid.changes, grid.editing) = (Changes::default(), None);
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

    /// Writes the rows in the grid to a CSV file the user picks.
    fn export_csv(&mut self, cx: &mut Context<Self>) {
        let rs = self.table.read(cx).delegate().rs.clone();
        if rs.columns.is_empty() {
            return;
        }
        let partial = self.paused || self.canceled;
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let name: String = self.name.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
        let chosen = cx.prompt_for_new_path(&dir, Some(&format!("{name}.csv")));
        self._export = Some(cx.spawn(async move |this, cx| {
            let path = match chosen.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.notice = Some(Err(format!("Couldn't open the save dialog: {e}")));
                        cx.notify();
                    });
                    return;
                }
                _ => return, // canceled
            };
            let rows = rs.rows();
            let written = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move { std::fs::File::create(&path).and_then(|f| yadbc_core::csv::write(&rs, f)) }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match written {
                    Ok(()) if partial => Ok(format!(
                        "Exported the {} rows loaded to {} (Load all first for the rest).",
                        fmt_count(rows),
                        path.display()
                    )),
                    Ok(()) => Ok(format!("Exported {} rows to {}.", fmt_count(rows), path.display())),
                    Err(e) => Err(format!("Couldn't write {}: {e}", path.display())),
                });
                cx.notify();
            });
        }));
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
        let grid = table.delegate();
        let (rows, cols) = (grid.rs.rows() + grid.changes.added.len(), grid.rs.columns.len());
        let cell = |r, c| grid.value(r, c).flatten().unwrap_or("").to_string();
        let text = match table.selection() {
            TableSelection::Cell(r, c) => cell(r, c),
            TableSelection::Row(r) => (0..cols).map(|c| cell(r, c)).collect::<Vec<_>>().join("\t"),
            TableSelection::Column(c) => (0..rows).map(|r| cell(r, c)).collect::<Vec<_>>().join("\n"),
            TableSelection::None => return,
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    /// The primary key of a plain table, from the sidebar's schema; `None` if it has none.
    fn primary_key(&self, schema: &str, table: &str, cx: &App) -> Option<Vec<String>> {
        let schemas = self.sidebar.read(cx).schemas.as_ref()?.as_ref().ok()?;
        let t = schemas.iter().find(|s| s.name == schema)?.tables.iter().find(|t| t.name == table)?;
        let pk: Vec<String> = t.columns.iter().filter(|c| c.primary_key).map(|c| c.name.clone()).collect();
        (t.kind == TableKind::Table && !pk.is_empty()).then_some(pk)
    }

    fn has_changes(&self, cx: &App) -> bool {
        !self.table.read(cx).delegate().changes.is_empty()
    }

    /// True, with a note in the status bar, when staged edits would be lost.
    pub fn unsaved(&mut self, cx: &mut Context<Self>) -> bool {
        let unsaved = self.has_changes(cx);
        if unsaved {
            self.notice = Some(Err("Save or discard your changes first.".into()));
            cx.notify();
        }
        unsaved
    }

    fn start_edit(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.pk.is_none() || self.running() {
            return;
        }
        let grid = self.table.read(cx).delegate();
        if grid.changes.deleted.contains(&row) {
            return;
        }
        let value = grid.value(row, col).flatten().unwrap_or("").to_string();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
        // Typing replaces the value, as in a spreadsheet.
        input.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all_from_edit_menu(window, cx);
        });
        // Enter or clicking away keeps the edit; Esc (in the key handler) drops it.
        self._edit = Some(cx.subscribe_in(&input, window, |this, _, ev, window, cx| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.finish_edit(true, window, cx);
            }
        }));
        self.table.update(cx, |t, cx| {
            t.delegate_mut().editing = Some((row, col, input));
            cx.notify();
        });
    }

    fn finish_edit(&mut self, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        self._edit = None;
        let table = self.table.clone();
        table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            let Some((row, col, input)) = grid.editing.take() else { return };
            let value = input.read(cx).value().to_string();
            // Leaving a NULL cell empty keeps it NULL; "Set NULL" is the way to clear a value.
            let unchanged = grid.value(row, col).map(|v| v.unwrap_or("")) == Some(value.as_str());
            if keep && !unchanged {
                grid.changes.set(&grid.rs, row, col, Some(value));
            }
            cx.notify();
        });
        self.table.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Applies `f` to the staged changes with the selected row, if any.
    fn change_selected(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Grid, usize, Option<usize>)) {
        self.table.update(cx, |t, cx| {
            let selection = t.selection();
            let col = match selection {
                TableSelection::Cell(_, c) => Some(c),
                _ => None,
            };
            if let Some(row) = Grid::selected_row(selection) {
                f(t.delegate_mut(), row, col);
                t.refresh(cx);
            }
        });
        cx.notify();
    }

    fn add_row(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            let cols = grid.rs.columns.len();
            grid.changes.add_row(cols);
            let last = grid.rs.rows() + grid.changes.added.len() - 1;
            t.refresh(cx);
            t.set_selection(TableSelection::Row(last), cx);
        });
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(browse), Some(pk)) = (self.browse.clone(), self.pk.clone()) else { return };
        let grid = self.table.read(cx).delegate();
        let statements = match grid.changes.to_changes(&grid.rs, &pk) {
            Ok(changes) => changes.iter().map(|c| change_sql(&self.session, &browse.schema, &browse.table, c)).collect::<Vec<_>>(),
            Err(e) => return self.notice = Some(Err(e)),
        };
        let count = grid.changes.count();
        let session = self.session.clone();
        self.notice = Some(Ok("Saving…".into()));
        self._saving = Some(cx.spawn_in(window, async move |this, cx| {
            let result = session.apply(statements).await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    this.table.update(cx, |t, _| t.delegate_mut().changes = Changes::default());
                    this.run(Run::Browse, window, cx);
                    this.notice = Some(Ok(format!("Saved {} {}.", count, if count == 1 { "row" } else { "rows" })));
                }
                // Nothing was applied; the edits stay staged to fix or discard.
                Err(e) => {
                    this.notice = Some(Err(format!("Nothing saved: {e}")));
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn discard(&mut self, cx: &mut Context<Self>) {
        self._edit = None;
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            (grid.changes, grid.editing) = (Changes::default(), None);
            t.refresh(cx);
        });
        self.notice = None;
        cx.notify();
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
                    grid.rs = Arc::new(ResultSet::new(cols));
                    grid.fit_widths(); // headers only for now; again once rows arrive
                    t.refresh(cx);
                }),
                Event::Rows(chunk) => {
                    let first = self.first_rows.is_none();
                    self.first_rows.get_or_insert(self.started.elapsed());
                    self.table.update(cx, |t, cx| {
                        let grid = t.delegate_mut();
                        // Copies only if an export is still reading the rows.
                        Arc::make_mut(&mut grid.rs).append(chunk);
                        if first {
                            grid.fit_widths();
                            t.refresh(cx);
                        }
                        cx.notify();
                    });
                }
                Event::Done { elapsed, rows } => {
                    self.done = Some((elapsed, rows));
                    let shown = self.table.read(cx).delegate().rs.rows() as u64;
                    let selected = !self.table.read(cx).delegate().rs.columns.is_empty();
                    self.record(Some(if selected { shown } else { rows }), None, cx);
                    if self.changes_schema {
                        self.sidebar.update(cx, |s, cx| s.reload(cx));
                    }
                }
                Event::Error { message, at } => {
                    self.done = Some((self.started.elapsed(), 0));
                    self.record(None, Some(message.clone()), cx);
                    self.error = Some(message);
                    let original = |at| self.bound.as_ref().map_or(at, |b| b.original_offset(at));
                    self.error_at = at.map(|at| self.sql_start + original(at));
                    if let Some(at) = self.error_at {
                        self.mark_error(at, cx);
                    }
                }
                Event::Canceled => {
                    self.canceled = true;
                    self.record(None, None, cx);
                }
            }
        }
        cx.notify();
    }

    fn status(&self, cx: &App) -> String {
        let rs = &self.table.read(cx).delegate().rs;
        let ms = |d: Option<Duration>| d.map_or("…".into(), |d| format!("{} ms", d.as_millis()));
        if let Some(Ok(note) | Err(note)) = &self.notice {
            return note.clone();
        }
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
                .flex_wrap()
                .gap_2()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(div().flex_1().min_w(px(220.)).child(Input::new(&self.filter).small().cleanable(true).aria_label("Filter rows")))
                .map(|bar| match &self.pk {
                    None if finished => bar.child(
                        div().text_color(cx.theme().muted_foreground).child("Read-only: no primary key"),
                    ),
                    None => bar,
                    Some(_) => {
                        let changes = self.table.read(cx).delegate().changes.count();
                        bar.child(Button::new("add-row").small().ghost().label("Add row").on_click(cx.listener(|this, _, _, cx| this.add_row(cx))))
                            .child(Button::new("delete-row").small().ghost().label("Delete row").on_click(cx.listener(|this, _, _, cx| {
                                this.change_selected(cx, |g, row, _| g.changes.toggle_delete(&g.rs, row))
                            })))
                            .child(Button::new("set-null").small().ghost().label("Set NULL").on_click(cx.listener(|this, _, _, cx| {
                                this.change_selected(cx, |g, row, col| {
                                    if let Some(col) = col.filter(|_| !g.changes.deleted.contains(&row)) {
                                        g.changes.set(&g.rs, row, col, None);
                                    }
                                })
                            })))
                            .when(changes > 0, |bar| {
                                bar.child(Button::new("discard").small().label("Discard").on_click(cx.listener(|this, _, _, cx| this.discard(cx))))
                                    .child(
                                        Button::new("save")
                                            .small()
                                            .primary()
                                            .label(format!("Save {changes} {}", if changes == 1 { "row" } else { "rows" }))
                                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                                    )
                            })
                    }
                })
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

    /// One input per `:name` parameter of the SQL last run from the editor.
    fn render_params(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.param_inputs.is_empty() {
            return None;
        }
        let theme = cx.theme();
        Some(
            h_flex()
                .flex_wrap()
                .gap_x_3()
                .gap_y_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .children(self.param_inputs.iter().map(|(name, input)| {
                    h_flex()
                        .gap_1()
                        .child(div().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(format!(":{name}")))
                        .child(div().w(px(180.)).child(Input::new(input).small().aria_label(format!("Value of :{name}"))))
                })),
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
            .child(div().flex_1())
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
        v_flex()
            .size_full()
            .text_sm()
            // Esc cancels a running query; otherwise the editor gets it.
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key != "escape" {
                    return;
                }
                if this.table.read(cx).delegate().editing.is_some() {
                    this.finish_edit(false, window, cx);
                    cx.stop_propagation();
                } else if this.running() {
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
                            .children(self.render_params(cx))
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
                    .text_color(if error || matches!(self.notice, Some(Err(_))) { cx.theme().danger } else { cx.theme().muted_foreground })
                    .child(div().flex_1().child(self.status(cx)))
                    .when(!running && !self.table.read(cx).delegate().rs.columns.is_empty(), |bar| {
                        bar.child(
                            Button::new("export-csv")
                                .xsmall()
                                .ghost()
                                .label("Export CSV")
                                .on_click(cx.listener(|this, _, _, cx| this.export_csv(cx))),
                        )
                    })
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
            .children(fps)
    }
}
