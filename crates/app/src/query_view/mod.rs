//! A connected session: SQL input, results grid, status bar.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, RopeExt as _};
use gpui_kit::component::resizable::{resizable_panel, v_resizable};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableEvent, TableSelection, TableState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::Session;
use yadbc_core::edit::change_sql;
use yadbc_core::history::{self, Entry};
use yadbc_core::schema::{Browse, TableKind};
use std::collections::BTreeMap;

use yadbc_sql::{Bound, bind, parameters, statement_at};
use yadbc_core::{Event, ResultSet};

use crate::changes::Changes;
use crate::history_panel::Recorder;
use crate::completions::SqlCompletions;
use crate::schema_tree::SchemaTree;

mod editing;
mod execution;
mod grid;
mod params;
mod plan;
mod render;
mod structure;

use execution::{Execution, Step};
use grid::Grid;
use crate::vim::VimCursor;
pub use params::ParamStore;

/// Rows loaded before a query pauses for "Load more". The database waits,
/// holding the rest, because nothing reads the stream until then.
const ROW_CAP: usize = 50_000;

actions!(yadbc, [CopySelection, ExtendUp, ExtendDown, ExtendLeft, ExtendRight, FormatSql, ExplainSql]);

type OnSort = Rc<dyn Fn(String, ColumnSort, &mut Window, &mut App)>;

pub enum TabEvent {
    /// A finished query went into the history.
    Recorded,
    /// The tab's script was written to disk.
    Saved,
    /// Open this SQL in a new tab.
    OpenSql(String),
}

/// How long typing pauses before the statement under the cursor is checked.
const CHECK_AFTER: Duration = Duration::from_millis(400);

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
    /// The last run: its phase, results and timings.
    exec: Execution,
    /// Where in the editor's text the error points, if the database said.
    error_at: Option<usize>,
    /// Offset of the text that ran within the editor, to place errors.
    sql_start: usize,
    /// Run again once the paused query has stopped.
    run_after: Option<Run>,
    /// Waiting for "Run anyway": the run, its SQL, and the starts of the
    /// statements that would change every row of a table.
    confirm: Option<(Run, String, Vec<String>)>,
    /// SQL the user chose to run anyway; it runs without asking again.
    confirmed: Option<String>,
    /// The last Explain's plan, shown instead of the results until something runs.
    plan: Option<Result<yadbc_core::explain::Plan, String>>,
    _explaining: Option<Task<()>>,
    /// Checks statements as they're typed, on a connection of its own: a failed
    /// check would abort a transaction the user has open on theirs.
    checker: Option<Session>,
    _check: Option<Task<()>>,
    /// Browsing: the rows (0), the table's structure (1) or its SQL (2).
    table_view: usize,
    /// The browsed table's structure, once loaded.
    structure: Option<Result<yadbc_core::structure::Structure, String>>,
    _structure_task: Option<Task<()>>,
    /// The structure's SQL, read-only.
    ddl: Option<Entity<EditorState>>,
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
    vim: VimCursor,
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
        let dialect = session.dialect();
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .placeholder("SQL. Ctrl+Enter runs the statement under the cursor, Ctrl+Shift+Enter runs all.")
                ;
            let sql = Rc::new(SqlCompletions { sidebar: sidebar.downgrade(), dialect });
            state.lsp_mut().completion_provider = Some(sql.clone());
            state.lsp_mut().hover_provider = Some(sql);
            state
        });
        let run_on_ctrl_enter = cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { secondary: true, shift } => this.run(Run::Editor { current: !shift }, window, cx),
            // The underline would drift once the text changes.
            InputEvent::Change => {
                this.clear_error_mark(cx);
                this.autosave(cx);
                this.schedule_check(cx);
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
            // A browsed table remembers the columns the user resized.
            TableEvent::ColumnWidthsChanged(widths) => {
                let grid = table.read(cx).delegate();
                let changed: Vec<(String, f32)> = widths
                    .iter()
                    .enumerate()
                    .filter(|(i, w)| grid.widths.get(*i) != Some(w))
                    .filter_map(|(i, w)| Some((grid.rs.columns.get(i)?.clone(), f32::from(*w))))
                    .collect();
                table.update(cx, |t, _| t.delegate_mut().widths = widths.clone());
                this.save_layout(|l| l.widths.extend(changed));
            }
            TableEvent::SelectRow(_) | TableEvent::SelectColumn(_) | TableEvent::ClearSelection => table.update(cx, |t, cx| {
                let grid = t.delegate_mut();
                (grid.anchor, grid.range) = (None, None);
                cx.notify();
            }),
            _ => {}
        });
        let vim = VimCursor::new(&editor, cx);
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
            exec: Execution::default(),
            error_at: None,
            sql_start: 0,
            run_after: None,
            confirm: None,
            confirmed: None,
            plan: None,
            _explaining: None,
            table_view: 0,
            checker: None,
            _check: None,
            structure: None,
            _structure_task: None,
            ddl: None,
            browse: None,
            filter,
            pk: None,
            notice: None,
            _edit: None,
            _saving: None,
            changes_schema: false,
            _reader: None,
            vim,
            _subscriptions: vec![
                follow_cursor,
                cx.observe_global::<crate::vim::Enabled>(|this, cx| this.update_vim_block(cx)),
                {
                    // Before the editor's own key bindings, so normal mode can take keys like Enter.
                    let weak = cx.entity().downgrade();
                    cx.intercept_keystrokes(move |ev, window, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if !this.completion_key(ev, window, cx) {
                                this.vim_key(ev, window, cx);
                            }
                        });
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

    /// Formats the selection, or all of the editor's SQL; Undo takes it back.
    fn format_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dialect = self.session.dialect();
        self.editor.update(cx, |e, cx| {
            let text = e.value().to_string();
            let range = match e.selected_range() {
                r if r.is_empty() => 0..text.len(),
                r => r,
            };
            let formatted = yadbc_sql::format(&text[range.clone()], dialect);
            if formatted.is_empty() || formatted == text[range.clone()] {
                return;
            }
            e.set_selected_range(range, cx);
            e.replace(formatted, window, cx);
        });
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
        let elapsed = self.exec.elapsed();
        let ran_at = history::now().saturating_sub(elapsed.as_secs());
        recorder.record(&Entry { sql, ran_at, elapsed, rows, error });
        cx.emit(TabEvent::Recorded);
    }

    pub fn open_table(&mut self, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(cx) {
            return;
        }
        self.browse = Some(Browse::new(schema, table));
        let sort = self.saved_layout().sort;
        if let Some(browse) = &mut self.browse {
            browse.order = sort;
        }
        (self.structure, self._structure_task) = (None, None);
        if self.table_view > 0 {
            self.load_structure(window, cx);
        }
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
        self.exec.is_running()
    }

    /// The SQL to run from the editor, trimmed, and where it starts: the selection,
    /// else with `current` the statement under the cursor, else everything.
    fn editor_sql(&self, current: bool, cx: &App) -> Option<(String, usize)> {
        let editor = self.editor.read(cx);
        let text = editor.value();
        let selection = editor.selected_range();
        let range = if !selection.is_empty() {
            selection
        } else if current {
            statement_at(&text, editor.cursor(), self.session.dialect())?
        } else {
            0..text.len()
        };
        let sql = text[range.clone()].trim();
        let start = range.start + (text[range.clone()].len() - text[range].trim_start().len());
        (!sql.is_empty()).then(|| (sql.to_string(), start))
    }

    /// Shows how the database runs the selection or the statement under the cursor.
    fn explain(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running() || self.exec.is_paused() || self.unsaved(cx) {
            return;
        }
        let Some((sql, _)) = self.editor_sql(true, cx) else { return };
        self.editor.update(cx, |e, cx| e.dismiss_completion_overlay(cx));
        let Some(sql) = self.bind_parameters(sql, false, window, cx) else { return };
        if yadbc_sql::statements(&sql, self.session.dialect()).len() > 1 {
            self.plan = Some(Err("Explain one statement at a time: select it, or put the cursor in it.".into()));
            return cx.notify();
        }
        self.plan = None;
        let session = self.session.clone();
        self._explaining = Some(cx.spawn(async move |this, cx| {
            let plan = yadbc_core::explain::explain(&session, &sql).await;
            let _ = this.update(cx, |this, cx| {
                this.plan = Some(plan);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn run(&mut self, what: Run, window: &mut Window, cx: &mut Context<Self>) {
        if self.exec.is_paused() {
            // Stop the paused query first: a connection runs one query at a time.
            self.run_after = Some(what);
            self.exec.cancel();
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
                let Some((sql, start)) = self.editor_sql(current, cx) else { return };
                self.sql_start = start;
                sql
            }
        };
        // An update or delete with no `where` changes every row: ask first. A
        // read-only connection would refuse it anyway.
        let unfiltered = if browse.is_some() || self.session.is_read_only() { vec![] } else { yadbc_sql::unfiltered_writes(&sql, self.session.dialect()) };
        self.confirm = None;
        if !unfiltered.is_empty() && self.confirmed.take().as_deref() != Some(sql.as_str()) {
            self.confirm = Some((what, sql, unfiltered));
            cx.notify();
            return;
        }
        self.last_run = what;
        (self.plan, self._explaining) = (None, None);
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
        self.exec = Execution::start(self.session.query(sql));
        self.error_at = None;
        let sort = self.browse.as_ref().and_then(|b| b.order.clone());
        let sortable = self.browse.is_some();
        self.pk = self.browse.as_ref().filter(|_| !self.session.is_read_only()).and_then(|b| self.primary_key(&b.schema, &b.table, cx));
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
        let Some(events) = self.exec.events() else { return };
        self.exec.resume();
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
                    this.exec.pause_at(limit)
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
        let partial = self.exec.is_partial();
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

    /// Adds the rows of a CSV file the user picks to the browsed table, all or
    /// none, matching the header's names to its columns.
    fn import_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browse) = &self.browse else { return };
        let (session, schema, table) = (self.session.clone(), browse.schema.clone(), browse.table.clone());
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        self._export = Some(cx.spawn_in(window, async move |this, cx| {
            let path = match chosen.await {
                Ok(Ok(Some(paths))) if !paths.is_empty() => paths[0].clone(),
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.notice = Some(Err(format!("Couldn't open the file dialog: {e}")));
                        cx.notify();
                    });
                    return;
                }
                _ => return, // canceled
            };
            let statements = cx
                .background_executor()
                .spawn({
                    let (path, session, table) = (path.clone(), session.clone(), table.clone());
                    async move {
                        let text = std::fs::read_to_string(&path).map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
                        let rows = yadbc_core::csv::read(&text)?;
                        Ok::<_, String>((rows.len().saturating_sub(1), yadbc_core::csv::inserts(&session, &schema, &table, &rows)?))
                    }
                })
                .await;
            let result = match statements {
                Ok((rows, statements)) => session.apply(statements).await.map(|()| rows),
                Err(e) => Err(e),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                // Reload first: running clears the notice.
                if result.is_ok() {
                    this.run(Run::Browse, window, cx);
                }
                this.notice = Some(match result {
                    Ok(rows) => Ok(format!("Imported {} rows into {table} from {}.", fmt_count(rows), path.display())),
                    Err(e) => Err(format!("Nothing imported: {e}")),
                });
                cx.notify();
            });
        }));
    }

    /// Where a browsed table's layout is kept, and its key there; none for
    /// connections that aren't saved.
    fn layout_place(&self) -> Option<(PathBuf, String)> {
        let browse = self.browse.as_ref()?;
        let connection = &self.recorder.as_ref()?.connection;
        let key = yadbc_core::layout::key(&browse.schema, &browse.table);
        // One saved connection reaches every database on its server.
        let key = self.session.database().map_or(key.clone(), |db| format!("{db}/{key}"));
        Some((yadbc_core::layout::path(connection), key))
    }

    fn saved_layout(&self) -> yadbc_core::layout::TableLayout {
        self.layout_place()
            .and_then(|(path, key)| yadbc_core::layout::load(&path).remove(&key))
            .unwrap_or_default()
    }

    fn save_layout(&self, change: impl FnOnce(&mut yadbc_core::layout::TableLayout)) {
        if let Some((path, key)) = self.layout_place() {
            // ponytail: a failed write only loses the layout; not worth a notice.
            let _ = yadbc_core::layout::update(&path, &key, change);
        }
    }

    fn load_more(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.read((!all).then_some(self.exec.loaded() + ROW_CAP), window, cx);
    }

    fn sort_by(&mut self, col: String, sort: ColumnSort, window: &mut Window, cx: &mut Context<Self>) {
        let Some(browse) = &mut self.browse else { return };
        browse.order = match sort {
            ColumnSort::Default => None,
            ColumnSort::Ascending => Some((col, false)),
            ColumnSort::Descending => Some((col, true)),
        };
        browse.page = 0;
        let sort = browse.order.clone();
        self.save_layout(|l| l.sort = sort);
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
    /// Once typing pauses, has the database check the statement under the
    /// cursor and underlines what it finds wrong.
    fn schedule_check(&mut self, cx: &mut Context<Self>) {
        self._check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CHECK_AFTER).await;
            let Ok(Some((session, checker, sql, start))) = this.update(cx, |this, cx| {
                if this.running() || this.exec.is_paused() {
                    return None;
                }
                let (sql, start) = this.editor_sql(true, cx)?;
                // `:name` parameters aren't SQL until bound.
                if !parameters(&sql, this.session.dialect()).is_empty() {
                    return None;
                }
                Some((this.session.clone(), this.checker.clone(), sql, start))
            }) else {
                return;
            };
            let checker = match checker {
                Some(c) => c,
                None => match session.fork().await {
                    Ok(c) => {
                        let _ = this.update(cx, |this, _| this.checker = Some(c.clone()));
                        c
                    }
                    Err(_) => return,
                },
            };
            let Err((message, at)) = yadbc_core::check::check(&checker, &sql).await else { return };
            let _ = this.update(cx, |this, cx| {
                let text = this.editor.read(cx).value();
                // Typing went on: the result is about text that's gone.
                if text.get(start..start + sql.len()) != Some(sql.as_str()) || this.running() {
                    return;
                }
                // Probably made by an earlier statement that hasn't run yet.
                let missing = ["does not exist", "no such table", "no such column"].iter().any(|m| message.contains(m));
                if missing && text.to_lowercase().contains("create ") {
                    return;
                }
                this.mark_error(start + at.unwrap_or(0), message, cx);
            });
        }));
    }

    fn mark_error(&mut self, at: usize, message: String, cx: &mut Context<Self>) {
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

    /// "Run anyway" on the warning about a statement with no `where`.
    fn run_anyway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((what, sql, _)) = self.confirm.take() else { return };
        self.confirmed = Some(sql);
        self.run(what, window, cx);
    }

    fn cancel(&mut self) {
        self.exec.cancel();
    }

    fn apply(&mut self, batch: Vec<Event>, cx: &mut Context<Self>) {
        for ev in batch {
            match self.exec.apply(ev) {
                Step::Nothing => {}
                Step::Follow(i) => self.show_result(i, cx),
                Step::GridRows { chunk, first } => {
                    let saved = if first { self.saved_layout().widths } else { Default::default() };
                    self.table.update(cx, |t, cx| {
                    let grid = t.delegate_mut();
                    // Copies only if an export is still reading the rows.
                    Arc::make_mut(&mut grid.rs).append(chunk);
                    if first {
                        grid.fit_widths(&saved);
                        t.refresh(cx);
                    }
                    cx.notify();
                    })
                }
                Step::Ended { rows, error: None } => {
                    self.record(rows, None, cx);
                    if rows.is_some() && self.changes_schema {
                        self.sidebar.update(cx, |s, cx| s.reload(cx));
                    }
                }
                Step::Ended { error: Some((message, at)), .. } => {
                    self.record(None, Some(message.clone()), cx);
                    let original = |at| self.bound.as_ref().map_or(at, |b| b.original_offset(at));
                    self.error_at = at.map(|at| self.sql_start + original(at));
                    if let Some(at) = self.error_at {
                        self.mark_error(at, message, cx);
                    }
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

    /// Puts result `i` of the run in the grid.
    fn show_result(&mut self, i: usize, cx: &mut Context<Self>) {
        let saved = self.saved_layout().widths;
        let exec = &mut self.exec;
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            match exec.show(i, std::mem::take(&mut grid.rs)) {
                Ok(rs) => grid.rs = rs,
                Err(kept) => return grid.rs = kept,
            }
            (grid.anchor, grid.range) = (None, None);
            grid.fit_widths(&saved);
            t.refresh(cx);
        });
        cx.notify();
    }

    fn status(&self, cx: &App) -> String {
        match &self.notice {
            Some(Ok(note) | Err(note)) => note.clone(),
            None => self.exec.status(&self.table.read(cx).delegate().rs),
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
    /// Ctrl+N and Ctrl+P move through the open completion menu, as Down and Up do.
    fn completion_key(&mut self, ev: &KeystrokeEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        use gpui_kit::component::input::{MoveDown, MoveUp};
        let m = &ev.keystroke.modifiers;
        if !m.control || m.shift || m.alt || m.platform || !self.editor.read(cx).completion_menu_state().open {
            return false;
        }
        match ev.keystroke.key.as_str() {
            "n" => window.dispatch_action(Box::new(MoveDown), cx),
            "p" => window.dispatch_action(Box::new(MoveUp), cx),
            _ => return false,
        }
        cx.stop_propagation();
        true
    }

    fn vim_key(&mut self, ev: &KeystrokeEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.vim.key(ev, &self.editor, window, cx) {
            cx.notify();
        }
    }

    fn update_vim_block(&mut self, cx: &mut Context<Self>) {
        if self.vim.follow(&self.editor, cx) {
            cx.notify();
        }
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
