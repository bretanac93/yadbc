//! A connected session: SQL input, results grid, status bar.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, RopeExt as _};
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableSelection, TableState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::connections::Session;
use yadbc_core::edit::change_sql;
use yadbc_core::history::{self, Entry};
use yadbc_core::schema::{Browse, TableKind};
use std::collections::BTreeMap;

use yadbc_sql::{Bound, bind, parameters, statement_at};
use yadbc_core::{Event, Query, ResultSet};

use crate::changes::Changes;
use crate::history_panel::Recorder;
use crate::completions::SqlCompletions;
use crate::schema_tree::SchemaTree;

mod editing;
mod grid;
mod params;
mod render;

use grid::Grid;
pub use params::ParamStore;

/// Rows loaded before a query pauses for "Load more". The database waits,
/// holding the rest, because nothing reads the stream until then.
const ROW_CAP: usize = 50_000;

actions!(yadbc, [CopySelection, ExtendUp, ExtendDown, ExtendLeft, ExtendRight]);

type OnSort = Rc<dyn Fn(String, ColumnSort, &mut Window, &mut App)>;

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
    /// Every result set of the last run, for a script with several. The one the grid
    /// shows is moved into it, leaving an empty one here at `shown`: one owner each,
    /// so appending rows never copies a result set.
    results: Vec<Arc<ResultSet>>,
    shown: usize,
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
    vim: crate::vim::Vim,
    /// Normal mode's block cursor: the kit's caret is a 1px line, so a fill over the character.
    vim_block: gpui_kit::component::input::RangeDecorationCollection,
    /// The character under the block, redrawn in the background color.
    vim_block_text: gpui_kit::component::input::TextDecorationCollection,
    /// What `vim_block` shows now. Setting it notifies the editor, which calls us
    /// again, so only set it when it changes.
    vim_block_at: Option<std::ops::Range<usize>>,
    /// Normal mode with no character under the cursor (empty text or line, or the end):
    /// the block is painted over the editor instead, see `render`.
    vim_bare: bool,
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
            extending: false,
            anchor: None,
            range: None,
        };
        let table = cx.new(|cx| TableState::new(grid, window, cx).cell_selectable(true).col_selectable(true));
        let edit_on_double_click = cx.subscribe_in(&table, window, |this, table, ev: &TableEvent, window, cx| match ev {
            TableEvent::DoubleClickedCell(row, col) => this.start_edit(*row, *col, window, cx),
            // With Shift held (click or arrows), the range grows from the anchor to this cell.
            TableEvent::SelectCell(row, col) => {
                table.update(cx, |t, cx| {
                    let grid = t.delegate_mut();
                    let shift = std::mem::take(&mut grid.extending) || window.modifiers().shift;
                    match grid.anchor.filter(|_| shift) {
                        Some((r, c)) => grid.range = Some((r.min(*row)..=r.max(*row), c.min(*col)..=c.max(*col))),
                        None => (grid.anchor, grid.range) = (Some((*row, *col)), None),
                    }
                    cx.notify();
                });
            }
            TableEvent::SelectRow(_) | TableEvent::SelectColumn(_) | TableEvent::ClearSelection => table.update(cx, |t, cx| {
                let grid = t.delegate_mut();
                (grid.anchor, grid.range) = (None, None);
                cx.notify();
            }),
            _ => {}
        });
        let (vim_block, vim_block_text) = editor.update(cx, |e, cx| {
            (e.create_range_decorations_collection(vec![], cx), e.create_decorations_collection(vec![], cx))
        });
        // Cursor moves by mouse or arrows too, so follow every editor change.
        let follow_cursor = cx.observe(&editor, |this, _, cx| this.update_vim_block(cx));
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
            results: vec![],
            shown: 0,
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
            vim: Default::default(),
            vim_block,
            vim_block_text,
            vim_block_at: None,
            vim_bare: false,
            _subscriptions: vec![
                follow_cursor,
                cx.observe_global::<crate::vim::Enabled>(|this, cx| this.update_vim_block(cx)),
                {
                    // Before the editor's own key bindings, so normal mode can take keys like Enter.
                    let weak = cx.entity().downgrade();
                    cx.intercept_keystrokes(move |ev, window, cx| {
                        let _ = weak.update(cx, |this, cx| this.vim_key(ev, window, cx));
                    })
                },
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
        (self.results, self.shown) = (vec![], 0);
        self.started = Instant::now();
        (self.first_rows, self.done, self.error, self.error_at, self.canceled) = (None, None, None, None, false);
        let sort = self.browse.as_ref().and_then(|b| b.order.clone());
        let sortable = self.browse.is_some();
        self.pk = self.browse.as_ref().and_then(|b| self.primary_key(&b.schema, &b.table, cx));
        self._edit = None;
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            (grid.rs, grid.sortable, grid.sort) = (Arc::default(), sortable, sort);
            (grid.changes, grid.editing, grid.anchor, grid.range) = (Changes::default(), None, None, None);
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
            TableSelection::Cell(..) if grid.range.is_some() => {
                let (rows, cols) = grid.range.clone().unwrap_or((0..=0, 0..=0));
                tsv(rows, cols, cell)
            }
            TableSelection::Cell(r, c) => cell(r, c),
            TableSelection::Row(r) => tsv(r..=r, 0..=cols.saturating_sub(1), cell),
            TableSelection::Column(c) => tsv(0..=rows.saturating_sub(1), c..=c, cell),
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
                Event::Columns(cols) => {
                    let rs = Arc::new(ResultSet::new(cols));
                    // The grid follows the newest result unless an earlier one was picked.
                    let follow = self.results.is_empty() || self.shown + 1 == self.results.len();
                    self.results.push(rs);
                    if follow {
                        self.show_result(self.results.len() - 1, cx);
                    }
                }
                Event::Rows(chunk) => {
                    let first = self.first_rows.is_none();
                    self.first_rows.get_or_insert(self.started.elapsed());
                    let last = self.results.len().saturating_sub(1);
                    if self.shown != last && last < self.results.len() {
                        Arc::make_mut(&mut self.results[last]).append(chunk);
                        continue;
                    }
                    self.table.update(cx, |t, cx| {
                        let grid = t.delegate_mut();
                        // Copies only if an export is still reading the rows.
                        let fresh = grid.rs.rows() == 0;
                        Arc::make_mut(&mut grid.rs).append(chunk);
                        if first || fresh {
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

    /// Shift+arrow: moves the selected cell by (`rows`, `cols`), growing the range from the anchor.
    pub(super) fn extend(&mut self, rows: isize, cols: isize, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let Some((r, c)) = t.selected_cell() else { return };
            let grid = t.delegate();
            let (last_row, last_col) = ((grid.rs.rows() + grid.changes.added.len()).saturating_sub(1), grid.rs.columns.len().saturating_sub(1));
            let row = r.saturating_add_signed(rows).min(last_row);
            let col = c.saturating_add_signed(cols).min(last_col);
            t.delegate_mut().extending = true;
            t.set_selected_cell(row, col, cx);
            t.scroll_to_row(row, cx);
        });
    }

    /// Puts result `i` in the grid, and the one it showed back in `results`.
    fn show_result(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(slot) = self.results.get_mut(i).map(std::mem::take) else { return };
        let old = self.shown;
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            let previous = std::mem::replace(&mut grid.rs, slot);
            (grid.anchor, grid.range) = (None, None);
            if let Some(back) = self.results.get_mut(old).filter(|_| old != i) {
                *back = previous;
            }
            grid.fit_widths();
            t.refresh(cx);
        });
        self.shown = i;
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

/// Cells as tab-separated lines, the way spreadsheets paste them.
// ponytail: a value holding a tab or newline isn't quoted; quote like CSV if that bites.
/// Values with a tab, line break or quote are quoted the way spreadsheets paste them.
fn tsv(rows: std::ops::RangeInclusive<usize>, cols: std::ops::RangeInclusive<usize>, cell: impl Fn(usize, usize) -> String) -> String {
    let quote = |v: String| match v.contains(['\t', '\n', '\r', '"']) {
        true => format!("\"{}\"", v.replace('"', "\"\"")),
        false => v,
    };
    rows.map(|r| cols.clone().map(|c| quote(cell(r, c))).collect::<Vec<_>>().join("\t")).collect::<Vec<_>>().join("\n")
}

impl QueryView {
    fn vim_key(&mut self, ev: &KeystrokeEvent, window: &mut Window, cx: &mut Context<Self>) {
        use crate::vim::Action;
        if !crate::vim::enabled(cx) || !self.editor.focus_handle(cx).is_focused(window) {
            return;
        }
        let (text, cursor) = {
            let editor = self.editor.read(cx);
            (editor.value().to_string(), editor.cursor())
        };
        let before = (self.vim.mode, self.vim.pending());
        let action = self.vim.key(&crate::vim::token(&ev.keystroke), &text, cursor);
        if action == Action::Pass {
            return;
        }
        cx.stop_propagation();
        self.editor.update(cx, |editor, cx| match action {
            Action::Pass | Action::Handled => {}
            Action::Move(at) => editor.set_selected_range(at..at, cx),
            Action::Select { range, reversed } => editor.set_selected_range_with_direction(range, reversed, cx),
            Action::Edit { range, text, cursor } => {
                editor.set_selected_range(range, cx);
                editor.replace(text, window, cx);
                editor.set_selected_range(cursor..cursor, cx);
            }
            Action::Undo => window.dispatch_action(Box::new(gpui_kit::component::input::Undo), cx),
            Action::Redo => window.dispatch_action(Box::new(gpui_kit::component::input::Redo), cx),
        });
        if before != (self.vim.mode, self.vim.pending()) {
            cx.notify();
        }
        self.update_vim_block(cx);
    }

    fn update_vim_block(&mut self, cx: &mut Context<Self>) {
        use gpui_kit::component::input::{RangeDecoration, RangeDecorationStyle, TextDecoration};
        let mut at_range = None;
        let normal = crate::vim::enabled(cx) && self.vim.mode == crate::vim::Mode::Normal;
        if normal {
            let editor = self.editor.read(cx);
            let (text, at) = (editor.text(), editor.cursor());
            // Nothing to cover on an empty line or at the end: `vim_bare` paints the block there.
            if let Some(c) = (at < text.len()).then(|| text.char(at)).filter(|c| *c != '\n') {
                at_range = Some(at..at + c.len_utf8());
            }
        }
        let bare = normal && at_range.is_none();
        if bare != self.vim_bare {
            self.vim_bare = bare;
            cx.notify();
        }
        if at_range == self.vim_block_at {
            return;
        }
        self.vim_block_at = at_range.clone();
        // Solid, in the caret's color: the kit's 1px caret (which can't be hidden)
        // blinks inside it unseen, and the character shows inverted, as in a terminal.
        let (caret, background) = (cx.theme().caret, cx.theme().highlight_theme.style.editor_background.unwrap_or(cx.theme().background));
        let blocks = at_range.clone().map(|r| RangeDecoration::new(r).with_style(RangeDecorationStyle::Fill).with_color(caret));
        let text = at_range.map(|r| TextDecoration::new(r, HighlightStyle { color: Some(background), ..Default::default() }));
        self.vim_block.set(blocks.into_iter().collect(), cx);
        self.vim_block_text.set(text.into_iter().collect(), cx);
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

#[cfg(test)]
mod tests {
    #[test]
    fn tsv_is_rows_of_tabbed_cells() {
        let cell = |r: usize, c: usize| format!("{r}{c}");
        assert_eq!(super::tsv(1..=2, 0..=2, cell), "10\t11\t12\n20\t21\t22");
        assert_eq!(super::tsv(3..=3, 1..=1, cell), "31");
        assert_eq!(super::tsv(0..=0, 0..=1, |_, c| ["a\tb", "say \"hi\""][c].into()), "\"a\tb\"\t\"say \"\"hi\"\"\"");
    }
}
