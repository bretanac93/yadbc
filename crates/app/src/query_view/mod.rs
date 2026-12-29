//! A connected session: SQL input, results grid, status bar.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState, RopeExt as _};
use gpui_kit::component::resizable::{h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableEvent, TableSelection, TableState};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::Session;
use yadbc_core::history::{self, Entry};
use yadbc_core::schema::{Browse, TableKind};
use std::collections::BTreeMap;

use yadbc_sql::{Bound, bind, parameters, statement_at};
use yadbc_core::{Event, Query, ResultSet, fmt_count, row_count};

use crate::changes::Changes;
use crate::history_panel::Recorder;
use crate::proposals::{Dispatch, Ended};
use crate::compare_results::Source;
use crate::completions::SqlCompletions;
use crate::schema_tree::{CatalogChanged, SchemaTree};

mod browsing;
mod checking;
mod columns;
mod confirm;
mod editing;
mod execution;
mod export;
mod grid;
mod navigation;
mod params;
mod plan;
mod preview;
mod relations;
mod render;
mod review;
mod search;
mod structure;
mod transaction;

use browsing::Browsing;
use columns::{Columns, OnArrange};
use transaction::Work;
use confirm::{Act, Import, Pending};
pub use confirm::Safety;
use execution::{Failure, Execution, Step};
use grid::Grid;
use search::{Search, SearchBar};
use crate::vim::VimCursor;
pub use params::ParamStore;

/// Rows loaded before a query pauses for "Load more". The database waits,
/// holding the rest, because nothing reads the stream until then.
const ROW_CAP: usize = 50_000;

actions!(
    yadbc,
    [
        StopFromGrid, CopySelection, ExtendUp, ExtendDown, ExtendLeft, ExtendRight, FormatSql, ExplainSql, PreviewCell, FollowReference, GoBack, GoForward, SearchResults,
        RunStatement, RunAll, BeginTransaction, CommitTransaction, RollbackTransaction
    ]
);

type OnSort = Rc<dyn Fn(String, ColumnSort, &mut Window, &mut App)>;
/// Follows the foreign key of a cell: (row, column).
type OnFollow = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;

pub enum TabEvent {
    /// A finished query went into the history.
    Recorded,
    /// The tab's script was written to disk.
    Saved,
    /// Open this SQL in a new tab.
    OpenSql(String),
    /// Close the tab, rolling back its transaction.
    Abandon,
}

/// How long typing pauses before the statement under the cursor is checked.
const CHECK_AFTER: Duration = Duration::from_millis(400);

/// How long typing pauses before the script is written.
const AUTOSAVE_AFTER: Duration = Duration::from_millis(500);

/// Something the tab loads in the background: Explain's plan, a table's
/// structure. One value, so a result can't sit beside a load still running.
pub(super) enum Load<T> {
    Idle,
    /// Dropping the task (going back to Idle) stops it.
    Loading(#[allow(dead_code, reason = "held, not read")] Task<()>),
    Ready(Result<T, String>),
}

impl<T> Load<T> {
    fn loaded(&self) -> Option<&T> {
        match self {
            Load::Ready(Ok(t)) => Some(t),
            _ => None,
        }
    }
}

/// Whose connection a tab's `session` is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Link {
    Own,
    /// The sidebar's, until this tab's own is ready. Nothing may run on it.
    Connecting,
    /// Still the sidebar's: this tab's own couldn't be opened.
    Failed,
}

pub struct QueryView {
    session: Session,
    link: Link,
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
    _import: Option<Task<()>>,
    export: export::Exports,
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
    safety: Safety,
    /// What waits for the user to confirm it.
    confirm: Option<Pending>,
    /// The agent's proposal this tab is running. One still being asked about is
    /// in `confirm`, and goes away with it.
    approved: Option<crate::proposals::Approved>,
    /// Checking an approval once more, then sending it.
    sending: Option<(Arc<Dispatch>, Task<()>)>,
    /// The last Explain's plan, shown instead of the results until something runs.
    plan: Load<yadbc_core::explain::Plan>,
    /// Cancels the Explain that `plan` is loading.
    explaining: Option<Arc<yadbc_core::Stopper>>,
    /// Checks statements as they're typed, on a connection of its own: a failed
    /// check would abort a transaction the user has open on theirs.
    checker: Option<Session>,
    _check: Option<Task<()>>,
    /// Browsing a table page by page, rather than running the editor's SQL.
    browsing: Option<Browsing>,
    /// The tables browsed before and after this one, for Back and Forward.
    history: relations::History,
    filter: Entity<InputState>,
    /// A message for the status bar from the last action: `Err` shows in red.
    notice: Option<Result<String, String>>,
    _edit: Option<Subscription>,
    _saving: Option<Task<()>>,
    tx: transaction::Tracked,
    /// The running statement changes the schema, so reload the sidebar after it.
    changes_schema: bool,
    _reader: Option<Task<()>>,
    vim: VimCursor,
    /// The selected row, field by field, beside the grid; `None` while closed.
    preview: Option<preview::Inspector>,
    search: Option<SearchBar>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy)]
enum Run {
    /// The selection, else with `current` the statement under the cursor, else everything.
    Editor { current: bool },
    /// The page `browse` describes.
    Browse,
    /// Not a run of its own, but it too has to wait for a paused query to stop.
    Transact(yadbc_core::TxCommand),
}

impl EventEmitter<TabEvent> for QueryView {}

impl QueryView {
    #[expect(clippy::too_many_arguments, reason = "each is something the workspace shares with its tabs")]
    /// `sidebar` is shared by the workspace's tabs: completions and primary keys come from it.
    pub fn new(
        session: Session,
        sidebar: Entity<SchemaTree>,
        name: SharedString,
        recorder: Option<Recorder>,
        params: Entity<ParamStore>,
        safety: Safety,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = session.with_timeout(safety.timeout);
        let dialect = session.dialect();
        let editor = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .placeholder(run_keys(cx));
            let sql = Rc::new(SqlCompletions { sidebar: sidebar.downgrade(), dialect });
            state.lsp_mut().completion_provider = Some(sql.clone());
            state.lsp_mut().hover_provider = Some(sql);
            state
        });
        let follow_typing = cx.subscribe_in(&editor, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                // The underline would drift once the text changes.
                this.clear_error_mark(cx);
                // An answer on its way is about the old text: it would open over the new.
                this.editor.update(cx, |e, cx| e.clear_hover_state(cx));
                this.autosave(cx);
                this.schedule_check(cx);
            }
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("WHERE …"));
        let apply_filter = cx.subscribe_in(&filter, window, |this, filter, event, window, cx| {
            let value = filter.read(cx).value().to_string();
            let Some(b) = &mut this.browsing else { return };
            let enter = matches!(event, InputEvent::PressEnter { .. });
            if (enter || matches!(event, InputEvent::Change)) && b.filter_applies(enter, &value) {
                let browse = Browse { filter: value, page: 0, ..b.browse.clone() };
                // Refused before it's the table's: later reloads would fail on it.
                if let Some(refusal) = Browsing::refusal(&browse.query(&this.session), this.session.dialect()) {
                    this.notice = Some(Err(refusal.into()));
                    return cx.notify();
                }
                b.browse = browse;
                b.start_at_top();
                this.run(Run::Browse, window, cx);
            }
        });
        let weak = cx.entity().downgrade();
        let on_sort: OnSort = Rc::new(move |col, sort, window, cx| {
            let _ = weak.update(cx, |this, cx| this.sort_by(col, sort, window, cx));
        });
        let weak = cx.entity().downgrade();
        let on_follow: OnFollow = Rc::new(move |row, col, window, cx| {
            let _ = weak.update(cx, |this, cx| this.follow_cell(row, col, window, cx));
        });
        let weak = cx.entity().downgrade();
        let on_arrange: OnArrange = Rc::new(move |change, window, cx| {
            let _ = weak.update(cx, |this, cx| this.arrange(change, window, cx));
        });
        let grid = Grid { on_sort: Some(on_sort), on_follow: Some(on_follow), on_arrange: Some(on_arrange), ..Grid::default() };
        let table = cx.new(|cx| TableState::new(grid, window, cx).cell_selectable(true).col_selectable(true));
        let edit_on_double_click = cx.subscribe_in(&table, window, |this, table, ev: &TableEvent, window, cx| match ev {
            TableEvent::DoubleClickedCell(row, place) => {
                if let Some(col) = table.read(cx).delegate().columns.at(*place) {
                    this.start_edit(*row, col, window, cx);
                }
            }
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
                let widths = grid.columns.by_result(widths, &grid.widths);
                let changed = browsing::changed_widths(&grid.widths, &widths, &grid.rs.columns);
                table.update(cx, |t, _| t.delegate_mut().widths = widths);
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
        let follow_catalog = cx.subscribe(&sidebar, |this, _, _: &CatalogChanged, cx| this.follow_catalog(cx));
        Self {
            session,
            link: Link::Own,
            recorder,
            params,
            param_inputs: vec![],
            _param_subscriptions: vec![],
            bound: None,
            last_run: Run::Editor { current: true },
            script: None,
            _autosave: None,
            _import: None,
            export: Default::default(),
            ran: None,
            name,
            editor,
            sidebar,
            table,
            exec: Execution::default(),
            error_at: None,
            sql_start: 0,
            run_after: None,
            safety,
            confirm: None,
            approved: None,
            sending: None,
            plan: Load::Idle,
            explaining: None,
            checker: None,
            _check: None,
            browsing: None,
            history: relations::History::default(),
            filter,
            notice: None,
            _edit: None,
            _saving: None,
            tx: Default::default(),
            changes_schema: false,
            _reader: None,
            vim,
            preview: None,
            search: None,
            _subscriptions: vec![
                follow_cursor,
                {
                    let mut size = crate::fonts::table_size(cx);
                    cx.observe_global::<crate::fonts::Appearance>(move |this, cx| {
                        let next = crate::fonts::table_size(cx);
                        if size == next {
                            return;
                        }
                        let scale = next / size;
                        size = next;
                        let saved = this.saved_layout().widths;
                        this.table.update(cx, |table, cx| {
                            let grid = table.delegate_mut();
                            grid::scale_widths(&grid.rs.columns, &mut grid.widths, &saved, scale);
                            table.refresh(cx);
                        });
                    })
                },
                cx.observe_global_in::<crate::shortcuts::Shortcuts>(window, |this, window, cx| {
                    let keys = run_keys(cx);
                    this.editor.update(cx, |editor, cx| editor.set_placeholder(keys, window, cx));
                }),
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
                follow_typing,
                follow_catalog,
                apply_filter,
                edit_on_double_click,
                // Whatever typing hasn't been written yet, when the tab closes or the app quits.
                cx.on_release(|this, cx| {
                    if let Some((dispatch, _)) = &this.sending {
                        dispatch.cancel();
                    }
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

    /// Runs a proposal the person approved, after the same questions as their
    /// own SQL, and notes how it ended.
    pub fn run_approved(&mut self, approved: crate::proposals::Approved, window: &mut Window, cx: &mut Context<Self>) {
        let sql = approved.sql().to_string();
        self.set_sql(sql.clone(), window, cx);
        if self.sql(cx) != sql {
            self.notice = Some(Err("Nothing ran. The editor couldn't preserve the approved SQL.".into()));
            return;
        }
        match self.caution(&sql) {
            Some(caution) => self.ask(Act::Approved(Box::new(approved)), sql, caution.unfiltered, window, cx),
            None => self.send_approved(approved, window, cx),
        }
    }

    /// Runs the approved SQL, not the editor's, if it still may. The last step
    /// of an approval, whatever was asked before it.
    fn send_approved(&mut self, approved: crate::proposals::Approved, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let dispatch = Arc::new(Dispatch::default());
        let ours = dispatch.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let sent = cx
                .background_executor()
                .spawn({
                    let dispatch = dispatch.clone();
                    async move { approved.send(&session, &dispatch) }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sending = None;
                match sent {
                    Ok((approved, query)) => {
                        dispatch.arrived(&query);
                        let sql = approved.sql().to_string();
                        this.notice = (this.sql(cx) != sql).then(|| Ok("Results are from the approved SQL. The editor has changed.".into()));
                        (this.approved, this.bound, this.sql_start) = (Some(approved), None, 0);
                        this.start(query, sql, None, window, cx);
                    }
                    Err(why) => {
                        this.notice = Some(Err(why));
                        cx.notify();
                    }
                }
            });
        });
        self.sending = Some((ours, task));
        cx.notify();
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

    /// Whether the script is safe to close, including when it needed no write.
    pub fn flush_script(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((_, saved)) = &self.script else { return true };
        if self.editor.read(cx).value().as_ref() == saved || self.save_script(cx) {
            return true;
        }
        cx.notify();
        false
    }

    /// Writes the script if the text changed; true if it wrote.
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

    /// Notes how an approved run ended, if this was one. `timed_out`: that it
    /// did, and what became of the transaction.
    fn end_approved(&mut self, rows: Option<u64>, error: Option<&Failure>, timed_out: Option<&str>) {
        let Some(approved) = self.approved.take() else { return };
        approved.end(match (error, timed_out) {
            (_, Some(message)) => Ended::TimedOut(message),
            (Some(e), _) => Ended::failed(&e.message, e.code.as_deref(), self.session.is_closed()),
            (None, _) if rows.is_none() => Ended::Canceled,
            (None, _) => Ended::Done { open: self.session.transaction().is_open() },
        });
    }

    /// Writes the query that just ended to the history.
    fn record(&mut self, rows: Option<u64>, error: Option<&Failure>, cx: &mut Context<Self>) {
        let (Some(recorder), Some(sql)) = (&self.recorder, self.ran.take()) else { return };
        let elapsed = self.exec.elapsed();
        let ran_at = history::now().saturating_sub(elapsed.as_secs());
        recorder.record(&Entry { sql, ran_at, elapsed, rows, error: error.map(|e| e.message.clone()) });
        cx.emit(TabEvent::Recorded);
    }

    pub fn open_table(&mut self, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.unsaved(cx) {
            return;
        }
        if !self.browses(schema, table)
            && let Some(from) = self.place(cx)
        {
            self.history.leave(from);
        }
        // Opening another table keeps the view: data, structure or SQL.
        let view = self.browsing.as_ref().map_or(0, |b| b.view);
        let sort = self.layout(schema, table).sort;
        self.browsing = Some(Browsing::new(schema, table, sort, view));
        if view > 0 {
            self.load_structure(window, cx);
        }
        self.name = table.to_string().into();
        self.filter.update(cx, |f, cx| f.set_value("", window, cx));
        self.run(Run::Browse, window, cx);
    }

    /// Shows the open table's SQL instead of its rows.
    pub fn show_definition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_table_view(2, window, cx);
    }

    /// The schema and name of the table it shows, if it's one.
    pub fn browsed(&self) -> Option<(&str, &str)> {
        self.browsing.as_ref().map(|b| (b.browse.schema.as_str(), b.browse.table.as_str()))
    }

    pub fn browses(&self, schema: &str, table: &str) -> bool {
        self.browsing.as_ref().is_some_and(|b| b.browse.schema == schema && b.browse.table == table)
    }

    /// The tab's results, to compare, and which one shows. `place` is its connection and database.
    pub fn results(&self, place: &str, cx: &App) -> (Vec<Source>, Option<usize>) {
        let grid = self.table.read(cx).delegate();
        let several = self.exec.result_count() > 1;
        let primary = self.browsing.as_ref().and_then(|b| self.primary_key(&b.browse.schema, &b.browse.table, cx)).unwrap_or_default();
        let mut shown = None;
        let sources = self
            .exec
            .loaded_results(&grid.rs)
            .enumerate()
            .map(|(n, (i, rs, partial))| {
                if i == self.exec.shown() {
                    shown = Some(n);
                }
                Source {
                    place: place.to_string(),
                    name: if several { format!("{} · Result {}", self.name, i + 1) } else { self.name.to_string() },
                    rs: rs.clone(),
                    partial: self.browsing.as_ref().and_then(|b| b.partial(rs.rows())).or(partial.then(|| "Only loaded rows are compared.".into())),
                    primary: primary.clone(),
                }
            })
            .collect();
        (sources, shown)
    }

    pub fn title(&self) -> SharedString {
        self.name.clone()
    }

    pub fn focus_editor(&self, window: &mut Window, cx: &mut App) {
        self.editor.update(cx, |e, cx| e.focus(window, cx));
    }

    /// A query or an Explain is under way: Cancel stops it, and nothing else starts.
    fn running(&self) -> bool {
        self.exec.is_running() || self.sending.is_some() || matches!(self.plan, Load::Loading(_))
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
        self.explain_confirmed(None, window, cx);
    }

    /// Like [`Self::explain`]. `confirmed` is the statement the user agreed to.
    fn explain_confirmed(&mut self, confirmed: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm = None;
        if self.running() || self.held() || self.exec.is_paused() || self.unsaved(cx) {
            return;
        }
        let Some((sql, _)) = self.editor_sql(true, cx) else { return };
        self.editor.update(cx, |e, cx| e.dismiss_completion_overlay(cx));
        let Some(sql) = self.bind_parameters(sql, false, window, cx) else { return };
        if yadbc_sql::statements(&sql, self.session.dialect()).len() > 1 {
            self.plan = Load::Ready(Err("Select one statement or place the cursor inside it.".into()));
            return cx.notify();
        }
        // What it's sent as: SQLite only plans the statement, the others run it.
        let sent = format!("explain {} {sql}", if matches!(self.session, Session::Sqlite(_)) { "query plan" } else { "analyze" });
        if self.asks_about_writes() && confirmed != Some(sql.as_str()) && self.caution(&sent).is_some() {
            return self.ask(Act::Explain, sql, vec![], window, cx);
        }
        let session = self.session.clone();
        let stopper = Arc::new(session.stopper());
        self.explaining = Some(stopper.clone());
        self.plan = Load::Loading(cx.spawn(async move |this, cx| {
            let plan = yadbc_core::explain::explain(&session, &sql, &stopper).await;
            let _ = this.update(cx, |this, cx| {
                this.plan = Load::Ready(plan);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn run(&mut self, what: Run, window: &mut Window, cx: &mut Context<Self>) {
        self.run_confirmed(what, None, window, cx);
    }

    /// Like [`Self::run`]. `confirmed` is the SQL the user agreed to, as it's
    /// sent; if what would run now is anything else, nothing runs.
    fn run_confirmed(&mut self, what: Run, confirmed: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm = None;
        if self.exec.is_paused() {
            // Stop the paused query first: a connection runs one query at a time.
            self.run_after = Some(what);
            self.stop_paused(what);
            self.read(None, window, cx);
            return;
        }
        if let Run::Transact(command) = what {
            return self.transact(command, window, cx);
        }
        if self.held() {
            match what {
                // Its new sort, page or filter is already shown: load it after.
                Run::Browse => self.run_after = Some(what),
                _ if self.link == Link::Failed && self.tx.busy.is_none() => self.notice = Some(Err("Nothing ran. Reconnect, then retry.".into())),
                Run::Editor { .. } | Run::Transact(_) => self.notice = Some(Err("Wait for the transaction or connection to finish, then retry.".into())),
            }
            return cx.notify();
        }
        if self.running() || self.unsaved(cx) {
            return;
        }
        self.notice = None;
        let browse = match what {
            Run::Browse => self.browsing.as_ref().map(|b| b.browse.clone()),
            Run::Editor { .. } | Run::Transact(_) => None,
        };
        let sql = match (what, &browse) {
            (Run::Browse, Some(b)) => {
                let sql = b.query(&self.session);
                // Show what runs, so it can be tweaked and rerun by hand.
                self.editor.update(cx, |e, cx| e.set_value(sql.clone(), window, cx));
                self.sql_start = 0;
                sql
            }
            (Run::Browse, None) | (Run::Transact(_), _) => return,
            (Run::Editor { current }, _) => {
                let Some((sql, start)) = self.editor_sql(current, cx) else { return };
                self.sql_start = start;
                sql
            }
        };
        self.last_run = what;
        self.editor.update(cx, |e, cx| e.dismiss_completion_overlay(cx));
        let sql = match self.bind_parameters(sql, browse.is_some(), window, cx) {
            Some(sql) => sql,
            None => return,
        };
        if confirmed.is_some_and(|agreed| agreed != sql) {
            self.notice = Some(Err("SQL changed. Nothing ran. Review and run again.".into()));
            return cx.notify();
        }
        // A browsed table's filter is typed by hand, so it's checked too.
        if confirmed != Some(sql.as_str())
            && let Some(caution) = self.caution(&sql)
        {
            return self.ask(Act::Run(what), sql, caution.unfiltered, window, cx);
        }
        self.start(self.session.query(sql.clone()), sql, browse, window, cx);
    }

    /// Shows `query`, just sent, which runs `sql`: the page `browse` describes, if any.
    fn start(&mut self, query: Query, sql: String, browse: Option<Browse>, window: &mut Window, cx: &mut Context<Self>) {
        self.plan = Load::Idle;
        self.ran = browse.is_none().then(|| sql.clone());
        if browse.is_none() {
            // Back and Forward move between tables; there's none now.
            (self.browsing, self.history) = (None, relations::History::default());
        }
        self.editor.update(cx, |e, cx| e.dismiss_completion_overlay(cx));
        self.clear_error_mark(cx);
        self.changes_schema = yadbc_sql::changes_schema(&sql, self.session.dialect());
        let last = std::mem::replace(&mut self.exec, Execution::start(query));
        self.error_at = None;
        let sort = browse.as_ref().and_then(|b| b.order.clone());
        let sortable = browse.is_some();
        let key_columns = browse.as_ref().map(|b| self.key_columns(&b.schema, &b.table, cx)).unwrap_or_default();
        let first_row = browse.as_ref().map_or(0, |b| b.page * Browse::PAGE_ROWS);
        let pk = browse.filter(|_| !self.session.is_read_only()).and_then(|b| self.primary_key(&b.schema, &b.table, cx));
        if let Some(b) = &mut self.browsing {
            (b.pk, b.review) = (pk, None);
        }
        self._edit = None;
        self.export.inserts = None;
        self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            grid.first_row = first_row;
            grid.end_run(&last);
            (grid.rs, grid.sortable, grid.sort, grid.key_columns) = (Arc::default(), sortable, sort, key_columns);
            (grid.changes, grid.editing, grid.anchor, grid.range) = (Changes::default(), None, None, None);
            grid.columns = Columns::default();
            t.refresh(cx);
        });
        self.follow_search(cx);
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

    /// Adds the rows of a CSV file the user picks to the browsed table, all or
    /// none, matching the header's names to its columns.
    fn import_csv(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.must_wait(cx) {
            return;
        }
        let Some(Browsing { browse, .. }) = &self.browsing else { return };
        let (session, schema, table) = (self.session.clone(), browse.schema.clone(), browse.table.clone());
        let chosen = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import".into()),
        });
        self._import = Some(cx.spawn_in(window, async move |this, cx| {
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
            // The session is the import's from here, so the transaction it joins
            // can't end meanwhile.
            let Ok(Some(within)) = this.update(cx, |this, cx| {
                if this.engaged() || this.exec.is_paused() {
                    this.notice = Some(Err("Nothing imported. Wait for the current operation or cancel it.".into()));
                    cx.notify();
                    return None;
                }
                this.tx.work = Some(Work::Import);
                this.notice = Some(Ok("Importing…".into()));
                cx.notify();
                Some(this.session.transaction())
            }) else {
                return;
            };
            // With masking, the only columns whose values the question may show.
            let Ok(visible) = this.update(cx, |this, cx| {
                let rs = &this.table.read(cx).delegate().rs;
                this.session.has_masks().then(|| rs.columns.iter().filter(|c| !review::is_masked(rs, c)).cloned().collect::<Vec<_>>())
            }) else {
                return;
            };
            // Reading and building the inserts can take a while for a big file.
            let import = cx
                .background_executor()
                .spawn(async move {
                    let text = std::fs::read_to_string(&path).map_err(|e| format!("Couldn't read {}: {e}", path.display()))?;
                    let rows = yadbc_core::csv::read(&text)?;
                    let statements = session.import_statements(&schema, &table, &rows)?;
                    let hide = |column: &str| visible.as_ref().is_some_and(|names| !names.iter().any(|n| n == column));
                    let shown = visible.is_some().then(|| session.import_preview(&schema, &table, &rows, hide)).transpose()?.filter(|shown| statements.first() != Some(shown));
                    Ok::<_, String>(Import { shown, table, path, rows: rows.len() - 1, statements, within })
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match import {
                Ok(import) if this.asks_about_writes() => {
                    (this.tx.work, this.notice) = (None, None);
                    let sql = import.preview();
                    this.ask(Act::Import(import), sql, vec![], window, cx);
                }
                Ok(import) => this.import(import, window, cx),
                Err(e) => {
                    this.tx.work = None;
                    this.notice = Some(Err(format!("Nothing imported: {e}")));
                    cx.notify();
                }
            });
        }));
    }

    fn import(&mut self, import: Import, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        self.tx.work = Some(Work::Import);
        self.notice = Some(Ok("Importing…".into()));
        self._import = Some(cx.spawn_in(window, async move |this, cx| {
            let Import { table, path, rows, statements, within, .. } = import;
            let result = session.apply_within(statements, within).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.tx.work = None;
                this.follow_transaction(false, cx);
                // Reload first: running clears the notice.
                if result.is_ok() {
                    this.run(Run::Browse, window, cx);
                }
                this.notice = Some(match result {
                    Ok(()) => Ok(format!("Imported {} into {table} from {}{}", row_count(rows as u64), path.display(), this.saved_where())),
                    Err(e) => Err(transaction::work_failed(Work::Import, &e, &this.session.transaction(), this.session.is_closed())),
                });
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Where the layout of `schema.table` is kept, and its key there; none for
    /// connections that aren't saved.
    fn layout_place(&self, schema: &str, table: &str) -> Option<(PathBuf, String)> {
        let connection = &self.recorder.as_ref()?.connection;
        let key = browsing::layout_key(self.session.database().as_deref(), schema, table);
        Some((yadbc_core::layout::path(connection), key))
    }

    fn layout(&self, schema: &str, table: &str) -> yadbc_core::layout::TableLayout {
        self.layout_place(schema, table)
            .and_then(|(path, key)| yadbc_core::layout::load(&path).remove(&key))
            .unwrap_or_default()
    }

    /// The browsed table's layout; the default otherwise.
    fn saved_layout(&self) -> yadbc_core::layout::TableLayout {
        let Some(b) = &self.browsing else { return Default::default() };
        b.layout.clone().unwrap_or_else(|| self.layout(&b.browse.schema, &b.browse.table))
    }

    fn save_layout(&mut self, change: impl FnOnce(&mut yadbc_core::layout::TableLayout)) {
        let mut layout = self.saved_layout();
        change(&mut layout);
        let Some(b) = &self.browsing else { return };
        let saved = self.layout_place(&b.browse.schema, &b.browse.table).map(|(path, key)| yadbc_core::layout::update(&path, &key, |l| l.clone_from(&layout)));
        if let Some(Err(e)) = &saved {
            self.notice = Some(Err(format!("Couldn't save the table's layout, so it lasts only while this tab shows it: {e}")));
        }
        if let Some(b) = &mut self.browsing {
            b.layout = (!matches!(saved, Some(Ok(())))).then_some(layout);
        }
    }

    fn load_more(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.read((!all).then_some(self.exec.loaded() + ROW_CAP), window, cx);
    }

    fn sort_by(&mut self, col: String, sort: ColumnSort, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &mut self.browsing else { return };
        let sort = b.sort(col, sort);
        self.run(Run::Browse, window, cx);
        // After the run, which clears what's said about the one before.
        self.save_layout(|l| l.sort = sort);
    }

    fn turn_page(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = &mut self.browsing else { return };
        b.turn_page(delta);
        self.run(Run::Browse, window, cx);
    }

    /// Whether the area below the editor has anything to show: a run, its
    /// parameters, a plan, or a browsed table.
    pub(super) fn has_results(&self) -> bool {
        self.exec.needs_results(!self.param_inputs.is_empty(), self.confirm.is_some())
            || !matches!(self.plan, Load::Idle)
            || self.browsing.is_some()
    }

    /// Ctrl+C in the grid: a cell's value, a row as tab-separated values, or a column, one value per line.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        let Some(text) = table.delegate().copied(table.selection()) else { return };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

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
            let Err(error) = yadbc_core::check::check(&checker, &sql).await else { return };
            let _ = this.update(cx, |this, cx| {
                // Maybe made in the open transaction, which the checker can't see.
                if error.missing && this.has_transaction() {
                    return;
                }
                let at = checking::underline_at(&this.editor.read(cx).value(), start, &sql, &error);
                if let Some(at) = at.filter(|_| !this.running()) {
                    this.mark_error(at, error.message, cx);
                }
            });
        }));
    }

    /// Underlines the word the error points at.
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

    /// Ends the innermost thing going on; false if there's none.
    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // What has the focus comes before what's running.
        if self.leave_inspector(window, cx) {
            return true;
        }
        if self.table.read(cx).delegate().editing.is_some() {
            self.finish_edit(false, window, cx);
        } else if self.is_searching(window, cx) {
            self.close_search(window, cx);
        } else if self.running() {
            self.cancel();
        } else if self.confirm.is_some() && !self.editor.read(cx).completion_menu_state().open {
            self.dismiss_confirm(window, cx);
        } else {
            return false;
        }
        true
    }

    fn cancel(&mut self) {
        // What waited for a paused query to stop goes with it.
        self.run_after = None;
        match &self.sending {
            // Its task says how that went: the SQL may be on its way already.
            Some((dispatch, _)) => dispatch.cancel(),
            None => self.exec.cancel(),
        }
        if let Load::Loading(_) = self.plan
            && let Some(stopper) = &self.explaining
        {
            stopper.cancel();
        }
    }

    fn apply(&mut self, batch: Vec<Event>, cx: &mut Context<Self>) {
        let (mut stopped, mut ended) = (false, false);
        for ev in batch {
            let timed_out = matches!(ev, Event::TimedOut { .. });
            match self.exec.apply(ev) {
                Step::Nothing => {}
                Step::Follow(i) => self.show_result(i, cx),
                Step::GridRows { chunk, first } => {
                    let saved = if first { self.saved_layout().widths } else { Default::default() };
                    self.table.update(cx, |t, cx| {
                    let grid = t.delegate_mut();
                    // Copies only the list of blocks, if an export still reads the rows.
                    Arc::make_mut(&mut grid.rs).append(chunk);
                    if first {
                        grid.fit_widths(&saved, crate::fonts::table_size(cx));
                        t.refresh(cx);
                    }
                    cx.notify();
                    })
                }
                Step::Ended { rows, error: None } => {
                    ended = true;
                    stopped = rows.is_none();
                    self.restore_place(cx);
                    self.end_approved(rows, None, None);
                    self.record(rows, None, cx);
                    if rows.is_some() && self.changes_schema {
                        self.sidebar.update(cx, |s, cx| s.reload(cx));
                    }
                }
                Step::Ended { error: Some(failure), .. } => {
                    ended = true;
                    stopped = true;
                    // An approved run's SQL isn't in the editor if that was edited since.
                    let edited = self.approved.as_ref().is_some_and(|a| a.sql() != self.sql(cx));
                    if let Some(b) = &mut self.browsing {
                        b.restore = None;
                    }
                    let ran = self.ran.as_ref().map_or(transaction::Ran::One, |sql| transaction::Ran::of(sql, self.session.dialect()));
                    let explained = timed_out.then(|| format!("{} {}", failure.message, self.after_timeout(ran)));
                    self.end_approved(None, Some(&failure), explained.as_deref());
                    self.record(None, Some(&failure), cx);
                    if let Some(explained) = explained {
                        self.exec.explain_timeout(explained);
                    }
                    let Failure { message, at, .. } = failure;
                    let at = at.filter(|_| !edited);
                    let original = |at| self.bound.as_ref().map_or(at, |b| b.original_offset(at));
                    self.error_at = at.map(|at| self.sql_start + original(at));
                    if let Some(at) = self.error_at {
                        self.mark_error(at, message, cx);
                    }
                }
            }
        }
        if ended {
            self.forget_missing_rows(cx);
        }
        self.follow_transaction(stopped, cx);
        cx.notify();
    }

    /// Shift+arrow: moves the selected cell by (`rows`, `cols`), growing the range from the anchor.
    pub(super) fn extend(&mut self, rows: isize, cols: isize, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let Some((r, c)) = t.selected_cell() else { return };
            let grid = t.delegate();
            let (last_row, last_col) = ((grid.rs.rows() + grid.changes.added.len()).saturating_sub(1), grid.columns.len().saturating_sub(1));
            let row = r.saturating_add_signed(rows).min(last_row);
            let col = c.saturating_add_signed(cols).min(last_col);
            t.delegate_mut().extending = true;
            t.set_selected_cell(row, col, cx);
            t.scroll_to_row(row, cx);
        });
    }

    /// Puts result `i` of the run in the grid, unless there are staged edits.
    fn show_result(&mut self, i: usize, cx: &mut Context<Self>) {
        if self.unsaved(cx) {
            return;
        }
        let saved = self.saved_layout();
        let exec = &mut self.exec;
        let shown = self.table.update(cx, |t, cx| {
            let grid = t.delegate_mut();
            if !grid.show(exec, i) {
                return false;
            }
            (grid.anchor, grid.range) = (None, None);
            grid.fit_widths(&saved.widths, crate::fonts::table_size(cx));
            true
        });
        if shown {
            // It asked about the rows of the result before.
            self.export.inserts = None;
            self.lay_out(self.browsing.is_some().then_some(&saved), cx);
        }
        // Its rows are all here, unless it's the one still being read.
        if !(self.exec.is_partial() && (self.running() || self.exec.is_paused())) {
            self.forget_missing_rows(cx);
        }
        self.follow_search(cx);
        cx.notify();
    }

    /// Once a result has all its rows: a selection from the run before may be past them.
    fn forget_missing_rows(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let selection = t.selection();
            if !t.delegate_mut().forget_missing_rows(selection) {
                t.clear_selection(cx);
            }
        });
    }

    fn status(&self, paged: bool, cx: &App) -> String {
        match &self.notice {
            Some(Ok(note) | Err(note)) => note.clone(),
            None => self.exec.status(&self.table.read(cx).delegate().rs, paged),
        }
    }
}

/// Cells as tab-separated lines, the way spreadsheets paste them.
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

/// The keys that run, for the empty editor.
fn run_keys(cx: &App) -> String {
    let keys = |action: &dyn Action, what| crate::shortcuts::text(action, cx).map(|keys| format!("{keys} {what}"));
    [keys(&RunStatement, "to run"), keys(&RunAll, "to run all")].into_iter().flatten().collect::<Vec<_>>().join(" · ")
}

/// `None` where there's no `/proc`.
fn rss_mb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb: u64 = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?.split_whitespace().next()?.parse().ok()?;
    Some(kb / 1024)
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
