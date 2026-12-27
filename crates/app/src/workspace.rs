//! A connected database: the schema sidebar and a tab per query or table.
//! Each tab has its own connection, so a slow or paused query in one tab never
//! holds up another, and Cancel only reaches its own tab's query.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::Session;

use crate::history_panel::{HistoryPanel, OpenSql, Recorder};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use yadbc_core::scripts;

use crate::compare_results::Source;
use crate::diagram::{DiagramEvent, DiagramView};
use crate::proposals::Approved;
use crate::quick_open::{self, Item, Kind, Place, Target};
use crate::query_view::{ParamStore, QueryView, Safety, TabEvent};
use crate::scripts_panel::{ScriptEvent, ScriptsPanel};
use crate::schema_tree::{self, OpenTable, SchemaTree};

actions!(yadbc, [NewTab, CloseTab, NextTab, PrevTab, CloseConnection, ShowSchema, ShowHistory, ShowScripts, ShowDiagram, ReloadSchema]);

const CONTEXT: &str = "Workspace";

/// How many tabs opened together connect at the same time. Ten takes most people's
/// tabs in one round. More only helps the tabs behind, as the one shown goes first
/// (50 tabs, 100 ms away: all in 2.5 s, against 0.9 s without a limit), while
/// servers often allow a hundred connections or fewer, logins under way included.
const CONNECTING_AT_ONCE: usize = 10;

pub fn bind_keys(cx: &mut App) {
    let mac = cfg!(target_os = "macos");
    cx.bind_keys([
        KeyBinding::new(if mac { "cmd-t" } else { "ctrl-t" }, NewTab, Some(CONTEXT)),
        KeyBinding::new(if mac { "cmd-w" } else { "ctrl-w" }, CloseTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-tab", NextTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some(CONTEXT)),
    ]);
}

/// Asks the shell to close this connection.
pub struct Back;

/// Asks the shell to open the workspace again on this session: the same
/// connection, another database.
pub struct Reopen {
    pub session: Session,
    pub database: String,
}

type DatabasePicker = Entity<gpui_kit::component::select::SelectState<Vec<SharedString>>>;

/// What a new tab starts with.
enum Opening {
    /// A new query tab, in a new script when there's a scripts folder. Runs the SQL if `run`.
    Query { sql: String, run: bool },
    /// An existing script, not run.
    Script(PathBuf),
    /// Its rows, or its SQL if `definition`.
    Table { schema: String, table: String, definition: bool },
    /// An agent's proposal, to run.
    Approved(Box<Approved>),
}

impl Opening {
    /// Whether it runs something at once, so it's no use without a connection.
    fn runs(&self) -> bool {
        match self {
            Opening::Query { run, .. } => *run,
            Opening::Script(_) => false,
            Opening::Table { .. } | Opening::Approved(_) => true,
        }
    }
}

/// What a new tab's editor starts with.
struct Contents {
    text: Option<String>,
    /// The file it's saved in.
    script: Option<PathBuf>,
    error: Option<String>,
}

/// A query tab's SQL goes in a file: an existing script, or a new one in
/// `scripts`. When that can't be made, the tab still has the SQL.
fn contents(what: &Opening, scripts: Option<&Path>) -> Contents {
    let sql = match what {
        Opening::Script(path) => {
            return match std::fs::read_to_string(path) {
                Ok(text) => Contents { text: Some(text), script: Some(path.clone()), error: None },
                Err(e) => Contents { text: None, script: None, error: Some(format!("Couldn't open {}: {e}", path.display())) },
            };
        }
        Opening::Table { .. } => return Contents { text: None, script: None, error: None },
        Opening::Query { sql, .. } => sql.as_str(),
        Opening::Approved(approved) => approved.sql(),
    };
    let created = scripts.map(|dir| scripts::create(dir).and_then(|p| std::fs::write(&p, sql).map(|()| p))).transpose();
    let (script, error) = match created {
        Ok(script) => (script, None),
        Err(e) => (None, Some(format!("Tab isn't saved. Couldn't create the script: {e}"))),
    };
    Contents { text: Some(sql.into()), script, error }
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Schema,
    History,
    Scripts,
}

/// The editor's tab header's height.
const HEADER: f32 = 36.;

pub struct Workspace {
    /// The sidebar's connection; tabs get their own, forked from it.
    session: Session,
    /// The connection's colour tag, drawn across the top.
    color: Option<String>,
    safety: Safety,
    sidebar: Entity<SchemaTree>,
    history: Option<Entity<HistoryPanel>>,
    recorder: Option<Recorder>,
    /// This connection's scratch files; `None` for a connection that isn't saved.
    scripts: Option<(PathBuf, Entity<ScriptsPanel>)>,
    params: Entity<ParamStore>,
    side: Side,
    tabs: Vec<Entity<QueryView>>,
    active: usize,
    /// Once shown, kept with what was expanded in it.
    diagram: Option<Entity<DiagramView>>,
    /// Whether the diagram is in place of the active tab.
    diagram_shown: bool,
    /// Tabs numbered "Query 1", "Query 2"…
    queries_opened: usize,
    /// Why the last tab couldn't open.
    error: Option<String>,
    _opening: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
    /// Postgres: the server's databases, to switch to another.
    databases: Option<DatabasePicker>,
    /// The same, for quick open; empty until listed.
    database_names: Vec<String>,
    /// Why switching databases failed.
    switch_error: Option<String>,
    _switching: Option<Task<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    Transaction,
    Write,
}

/// A rollback can be confirmed, but a save or import must finish first.
/// Apply the same priority across tabs and across connections.
pub fn quit_hold(holds: impl Iterator<Item = Option<Hold>>) -> Option<(usize, Hold)> {
    let mut first = None;
    for (ix, hold) in holds.enumerate() {
        match hold {
            Some(Hold::Write) => return Some((ix, Hold::Write)),
            Some(Hold::Transaction) if first.is_none() => first = Some((ix, Hold::Transaction)),
            _ => {}
        }
    }
    first
}

impl EventEmitter<Back> for Workspace {}
impl EventEmitter<Reopen> for Workspace {}

impl Workspace {
    pub fn new(
        session: Session,
        sql: Option<String>,
        saved: Option<yadbc_core::connections::Connection>,
        recorder: Option<Recorder>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sidebar = cx.new(|cx| SchemaTree::new(session.clone(), window, cx));
        let open_table = cx.subscribe_in(&sidebar, window, |this, _, ev: &OpenTable, window, cx| {
            this.open_table(ev.schema.clone(), ev.table.clone(), false, window, cx);
        });
        let color = saved.as_ref().and_then(|c| c.color.clone());
        let safety = Safety::new(saved.as_ref());
        let connection = saved.map(|c| c.id);
        let history = recorder.clone().map(|r| cx.new(|cx| HistoryPanel::new(r.history, r.connection, window, cx)));
        // An index, trigger or function's definition, to read or change.
        let open_definition = cx.subscribe_in(&sidebar, window, |this, _, ev: &OpenSql, window, cx| {
            this.open(vec![Opening::Query { sql: ev.0.clone(), run: false }], window, cx);
        });
        let show_diagram = cx.subscribe_in(&sidebar, window, |this, _, _: &schema_tree::ShowDiagram, window, cx| this.show_diagram(window, cx));
        let mut subscriptions = vec![open_table, open_definition, show_diagram];
        if let Some(history) = &history {
            subscriptions.push(cx.subscribe_in(history, window, |this, _, ev: &OpenSql, window, cx| {
                this.open(vec![Opening::Query { sql: ev.0.clone(), run: false }], window, cx);
            }));
        }
        let params = cx.new(|_| ParamStore::new(connection.as_deref().map(yadbc_core::params::path)));
        let scripts = connection.map(|c| {
            let dir = scripts::dir(&c);
            let panel = cx.new(|_| ScriptsPanel::new(dir.clone()));
            subscriptions.push(cx.subscribe_in(&panel, window, Self::on_script_event));
            (dir, panel)
        });
        let mut this = Self {
            session,
            color,
            safety,
            sidebar,
            history,
            recorder,
            scripts,
            params,
            side: Side::Schema,
            tabs: vec![],
            active: 0,
            diagram: None,
            diagram_shown: false,
            queries_opened: 0,
            error: None,
            _opening: vec![],
            _subscriptions: subscriptions,
            databases: None,
            database_names: vec![],
            switch_error: None,
            _switching: None,
        };
        this.load_databases(window, cx);
        // The script tabs open last time come back; else the latest script; else one new tab.
        let restored: Vec<Opening> = match (&sql, &this.scripts) {
            (None, Some((dir, _))) => {
                let open = scripts::open_tabs(dir);
                let open = if open.is_empty() { scripts::list(dir).unwrap_or_default().into_iter().take(1).map(|s| s.path).collect() } else { open };
                open.into_iter().map(Opening::Script).collect()
            }
            _ => vec![],
        };
        if restored.is_empty() {
            this.open(vec![Opening::Query { run: sql.is_some(), sql: sql.unwrap_or_default() }], window, cx);
        } else {
            this.open(restored, window, cx);
        }
        this
    }

    /// Opens tabs, in order; the last one is shown. Those that run something open
    /// once their own connection is ready.
    fn open(&mut self, what: Vec<Opening>, window: &mut Window, cx: &mut Context<Self>) {
        if !what.iter().any(Opening::runs) {
            return self.open_ahead(what, window, cx);
        }
        let session = self.session.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            for what in what {
                let session = session.fork().await;
                let opened = this.update_in(cx, |this, window, cx| match session {
                    Ok(session) => this.add_tab(session, what, window, cx),
                    Err(e) => {
                        this.error = Some(format!("Couldn't open a tab: {e}"));
                        cx.notify();
                    }
                });
                if opened.is_err() {
                    return;
                }
            }
        });
        self._opening.retain(|t| !t.is_ready());
        self._opening.push(task);
    }

    /// Opens tabs at once, to read and edit while their connections are made. The
    /// list to reopen next time is written whole, so leaving early loses none.
    fn open_ahead(&mut self, what: Vec<Opening>, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let before = self.tabs.len();
        for what in what {
            self.push_tab(self.session.clone(), what, window, cx);
        }
        let mut waiting: VecDeque<_> = self.tabs[before..].iter().map(Entity::downgrade).collect();
        if waiting.is_empty() {
            return cx.notify();
        }
        for tab in &self.tabs[before..] {
            tab.update(cx, |t, _| t.await_connection());
        }
        self.remember_tabs(cx);
        self.activate(self.tabs.len() - 1, window, cx);
        // The one shown is the one waited for.
        waiting.rotate_right(1);
        self._opening.retain(|t| !t.is_ready());
        let lines = waiting.len().min(CONNECTING_AT_ONCE);
        let waiting = Rc::new(RefCell::new(waiting));
        for _ in 0..lines {
            let (session, waiting) = (self.session.clone(), waiting.clone());
            self._opening.push(cx.spawn(async move |_, cx| {
                loop {
                    let Some(tab) = waiting.borrow_mut().pop_front() else { return };
                    // Closed before its turn.
                    if tab.upgrade().is_none() {
                        continue;
                    }
                    let own = session.fork().await;
                    let _ = tab.update(cx, |t, cx| t.connected(own, cx));
                }
            }));
        }
    }

    fn add_tab(&mut self, session: Session, what: Opening, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let before = self.tabs.len();
        self.push_tab(session, what, window, cx);
        if self.tabs.len() > before {
            self.remember_tabs(cx);
            self.activate(before, window, cx);
        }
        cx.notify();
    }

    fn push_tab(&mut self, session: Session, what: Opening, window: &mut Window, cx: &mut Context<Self>) {
        let Contents { text, script, error } = contents(&what, self.scripts.as_ref().map(|(dir, _)| dir.as_path()));
        if error.is_some() {
            self.error = error;
        }
        if matches!(what, Opening::Script(_)) && text.is_none() {
            return;
        }
        let title = match &what {
            Opening::Table { table, .. } => table.clone(),
            _ => {
                self.queries_opened += 1;
                format!("Query {}", self.queries_opened)
            }
        };
        let (sidebar, recorder, params, safety) = (self.sidebar.clone(), self.recorder.clone(), self.params.clone(), self.safety.clone());
        let tab = cx.new(|cx| {
            let mut view = QueryView::new(session, sidebar, title.into(), recorder, params, safety, window, cx);
            if let Some(text) = &text {
                view.set_sql(text.clone(), window, cx);
            }
            match what {
                Opening::Query { sql, run: true } => view.run_sql(sql, window, cx),
                Opening::Table { schema, table, definition } => {
                    view.open_table(&schema, &table, window, cx);
                    if definition {
                        view.show_definition(window, cx);
                    }
                }
                Opening::Approved(approved) => view.run_approved(*approved, window, cx),
                _ => {}
            }
            if let Some((path, text)) = script.zip(text) {
                view.attach_script(path, text, cx);
            }
            view
        });
        // Tab titles follow what the tab shows.
        self._subscriptions.push(cx.observe(&tab, |_, _, cx| cx.notify()));
        self._subscriptions.push(cx.subscribe_in(&tab, window, |this, tab, ev: &TabEvent, window, cx| match ev {
            TabEvent::Recorded => {
                if let Some(history) = &this.history {
                    history.update(cx, |h, cx| h.reload(cx));
                }
            }
            TabEvent::Saved => this.reload_scripts(cx),
            TabEvent::OpenSql(sql) => this.open(vec![Opening::Query { sql: sql.clone(), run: false }], window, cx),
            TabEvent::Abandon => {
                // Rolling back was agreed to, not losing edits still to be saved.
                if let Some(ix) = this.tabs.iter().position(|t| t == tab)
                    && !tab.update(cx, |t, cx| t.unsaved(cx) || !t.flush_script(cx))
                {
                    this.drop_tab(ix, window, cx);
                }
            }
        }));
        self.tabs.push(tab);
    }

    /// Notes which scripts have tabs, to reopen them next time.
    fn remember_tabs(&mut self, cx: &mut Context<Self>) {
        let Some((dir, _)) = &self.scripts else { return };
        let open: Vec<PathBuf> = self.tabs.iter().filter_map(|t| t.read(cx).script().map(PathBuf::from)).collect();
        if let Err(e) = scripts::set_open_tabs(dir, &open) {
            crate::report(format!("couldn't note the open scripts: {e}"));
        }
        self.reload_scripts(cx);
    }

    fn reload_scripts(&mut self, cx: &mut Context<Self>) {
        if let Some((_, panel)) = &self.scripts {
            panel.update(cx, |p, cx| p.reload(cx));
        }
    }

    /// Every tab's results, to compare, and which one shows.
    pub fn results(&self, place: &str, cx: &App) -> (Vec<Source>, Option<usize>) {
        let (mut all, mut current) = (vec![], None);
        for (i, tab) in self.tabs.iter().enumerate() {
            let (results, shown) = tab.read(cx).results(place, cx);
            if i == self.active {
                current = shown.map(|n| all.len() + n);
            }
            all.extend(results);
        }
        (all, current)
    }

    /// The names of the schemas loaded, in the sidebar's order.
    pub fn schema_names(&self, cx: &App) -> Vec<String> {
        match &self.sidebar.read(cx).schemas {
            Some(Ok(schemas)) => schemas.iter().map(|s| s.name.clone()).collect(),
            _ => vec![],
        }
    }

    /// The sidebar's connection, to fork a tab's from.
    pub fn session(&self) -> Session {
        self.session.clone()
    }

    /// Opens `sql` in a new tab, not run; ready once the tab holds it.
    pub fn open_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let session = self.session.clone();
        cx.spawn_in(window, async move |this, cx| {
            let session = session.fork().await.map_err(|e| format!("couldn't connect: {e}"))?;
            let opened = this.update_in(cx, |this, window, cx| {
                this.add_tab(session, Opening::Query { sql: sql.clone(), run: false }, window, cx);
                let held = this.tabs.last().map(|t| t.read(cx).sql(cx)).unwrap_or_default();
                // The editor may change line endings.
                if held.replace('\r', "") == sql.replace('\r', "") { Ok(()) } else { Err("the editor couldn't preserve the SQL.".into()) }
            });
            opened.unwrap_or_else(|_| Err("the connection was closed.".into()))
        })
    }

    /// Runs an approved proposal in a new tab, on `session`.
    pub fn run_approved(&mut self, session: Session, approved: Approved, window: &mut Window, cx: &mut Context<Self>) {
        self.add_tab(session, Opening::Approved(Box::new(approved)), window, cx);
    }

    /// Shows the diagram of the tables in place of the tabs, the open table first.
    fn show_diagram(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.tabs.get(self.active).and_then(|t| t.read(cx).browsed()).map(|(s, t)| (s.to_string(), t.to_string()));
        let diagram = match &self.diagram {
            Some(diagram) => diagram.clone(),
            None => {
                let diagram = cx.new(|cx| DiagramView::new(self.sidebar.clone(), window, cx));
                self._subscriptions.push(cx.subscribe_in(&diagram, window, |this, _, ev: &DiagramEvent, window, cx| match ev {
                    DiagramEvent::Close => this.activate(this.active, window, cx),
                    DiagramEvent::Open { schema, table, definition } => this.open_table(schema.clone(), table.clone(), *definition, window, cx),
                }));
                self.diagram.insert(diagram).clone()
            }
        };
        diagram.update(cx, |d, cx| {
            if let Some((schema, table)) = table {
                d.reveal(&schema, &table, window, cx);
            }
            d.focus_handle(cx).focus(window, cx);
        });
        self.diagram_shown = true;
        cx.notify();
    }

    /// Shows the table's tab, or opens one; on its SQL if `definition`.
    fn open_table(&mut self, schema: String, table: String, definition: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.iter().position(|t| t.read(cx).browses(&schema, &table)) {
            Some(i) => {
                self.activate(i, window, cx);
                if definition {
                    self.tabs[i].update(cx, |t, cx| t.show_definition(window, cx));
                }
            }
            None => self.open(vec![Opening::Table { schema, table, definition }], window, cx),
        }
    }

    /// Shows the script's tab, or opens one.
    fn open_script(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match self.tab_with_script(&path, cx) {
            Some(i) => self.activate(i, window, cx),
            None => self.open(vec![Opening::Script(path)], window, cx),
        }
    }

    /// Opens what was picked in quick open. SQL goes in a tab to review, never run.
    pub fn open_target(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            Target::Table { schema, table } => self.open_table(schema, table, false, window, cx),
            Target::Script(path) => self.open_script(path, window, cx),
            Target::Sql(sql) => self.open(vec![Opening::Query { sql, run: false }], window, cx),
            Target::Database(name) if self.session.database().as_ref() != Some(&name) => self.switch_database(name, window, cx),
            Target::Schema(name) => {
                self.show(Side::Schema, cx);
                self.sidebar.update(cx, |s, cx| s.reveal_schema(&name, window, cx));
            }
            // Showing the workspace was all there was to do.
            Target::Connection | Target::Database(_) | Target::Command(_) | Target::Saved(_) | Target::Theme(_) => {}
        }
    }

    /// What quick open lists from this connection's server: its databases, and
    /// what's in the current one. `place` is the connection and database.
    pub fn quick_open_items(&self, place: &[&str], source: usize, cx: &App) -> Vec<Item> {
        let server = Place::new(&place[..1], None);
        let databases = self.database_names.iter().map(|d| Item::new(Kind::Database, d, &server, Some(source), Target::Database(d.clone())));
        let mut items: Vec<Item> = databases.collect();
        if let Some(Ok(schemas)) = &self.sidebar.read(cx).schemas {
            items.extend(quick_open::objects(schemas, place, source));
        }
        items
    }

    /// The schema sidebar while it's still loading, to wait for.
    pub fn loading_schema(&self, cx: &App) -> Option<Entity<SchemaTree>> {
        self.sidebar.read(cx).schemas.is_none().then(|| self.sidebar.clone())
    }

    fn show(&mut self, side: Side, cx: &mut Context<Self>) {
        self.side = side;
        // Fresh modification times when the list shows.
        if side == Side::Scripts {
            self.reload_scripts(cx);
        }
        cx.notify();
    }

    fn tab_with_script(&self, path: &std::path::Path, cx: &App) -> Option<usize> {
        self.tabs.iter().position(|t| t.read(cx).script() == Some(path))
    }

    fn on_script_event(&mut self, panel: &Entity<ScriptsPanel>, ev: &ScriptEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            ScriptEvent::New => self.open(vec![Opening::Query { sql: String::new(), run: false }], window, cx),
            ScriptEvent::Open(path) => self.open_script(path.clone(), window, cx),
            ScriptEvent::Rename(path, name) => {
                // Write what's typed first, so the file that moves is current.
                let tab = self.tab_with_script(path, cx).map(|i| self.tabs[i].clone());
                if let Some(tab) = &tab
                    && !tab.update(cx, |t, cx| t.flush_script(cx))
                {
                    return self.activate(self.tab_with_script(path, cx).unwrap_or(self.active), window, cx);
                }
                match scripts::rename(path, name) {
                    Ok(new) => {
                        if let Some(tab) = tab {
                            tab.update(cx, |t, cx| {
                                let text = t.sql(cx);
                                t.attach_script(new, text, cx);
                            });
                        }
                        panel.update(cx, |p, _| p.error = None);
                        self.remember_tabs(cx);
                    }
                    Err(e) => panel.update(cx, |p, cx| {
                        p.error = Some(e);
                        cx.notify();
                    }),
                }
            }
            ScriptEvent::Delete(path) => {
                if let Some(i) = self.tab_with_script(path, cx) {
                    if self.tabs[i].update(cx, |t, cx| t.must_stay(cx)) {
                        return self.activate(i, window, cx);
                    }
                    self.tabs[i].update(cx, |t, _| t.detach_script());
                    self.close(i, window, cx);
                }
                if let Err(e) = std::fs::remove_file(path) {
                    panel.update(cx, |p, _| p.error = Some(format!("Couldn't delete the script: {e}")));
                }
                self.remember_tabs(cx);
            }
        }
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = ix.min(self.tabs.len().saturating_sub(1));
        self.diagram_shown = false;
        if let Some(tab) = self.tabs.get(self.active) {
            tab.update(cx, |t, cx| t.focus_editor(window, cx));
        }
        cx.notify();
    }

    /// Lists the server's databases for the picker: only when there's another to switch to.
    fn load_databases(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        self._switching = Some(cx.spawn_in(window, async move |this, cx| {
            let Some(Ok((current, all))) = session.databases().await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                this.database_names = all.clone();
                if all.len() < 2 {
                    return;
                }
                let items: Vec<SharedString> = all.into_iter().map(SharedString::from).collect();
                let at = items.iter().position(|d| *d == current).map(IndexPath::new);
                let picker = cx.new(|cx| gpui_kit::component::select::SelectState::new(items, at, window, cx));
                let sub = cx.subscribe_in(&picker, window, |this, _, ev: &gpui_kit::component::select::SelectEvent<Vec<SharedString>>, window, cx| {
                    let gpui_kit::component::select::SelectEvent::Confirm(Some(name)) = ev else { return };
                    this.switch_database(name.to_string(), window, cx);
                });
                this._subscriptions.push(sub);
                this.databases = Some(picker);
                cx.notify();
            });
        }));
    }

    /// Opens the workspace again on `database`, once connected; unless a tab has
    /// unsaved edits: that tab shows instead, as on going back.
    fn switch_database(&mut self, database: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|t| t.update(cx, |t, cx| t.unsaved(cx))) {
            self.switch_error = Some("Save or discard your edits first.".into());
            self.activate(ix, window, cx);
            return;
        }
        if self.show_unfinished(window, cx) {
            self.switch_error = Some("Finish the transaction or wait for the save.".into());
            return;
        }
        let session = self.session.clone();
        self.switch_error = None;
        self._switching = Some(cx.spawn(async move |this, cx| {
            let result = session.with_database(&database).await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(session) => cx.emit(Reopen { session, database: database.clone() }),
                Err(e) => {
                    this.switch_error = Some(format!("Couldn't open {database}: {e}"));
                    cx.notify();
                }
            });
        }));
    }

    /// Focuses the diagram or the active tab's editor, whichever shows, as on
    /// coming back to this connection.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.diagram.as_ref().filter(|_| self.diagram_shown) {
            Some(diagram) => diagram.focus_handle(cx).focus(window, cx),
            None => self.activate(self.active, window, cx),
        }
    }

    /// Flush pending script saves before another workspace restores the same files.
    pub fn can_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(ix) = self.tabs.iter().position(|tab| tab.update(cx, |t, cx| t.must_stay(cx) || t.unsaved(cx) || !t.flush_script(cx))) {
            self.activate(ix, window, cx);
            return false;
        }
        true
    }

    pub fn quit_hold(&self, cx: &App) -> Option<(usize, Hold)> {
        quit_hold(self.tabs.iter().map(|tab| {
            let tab = tab.read(cx);
            if tab.writing() { Some(Hold::Write) } else { tab.has_transaction().then_some(Hold::Transaction) }
        }))
    }

    pub fn closing_tab(&self, cx: &App) -> bool {
        self.tabs.iter().any(|tab| tab.read(cx).closing())
    }

    pub fn prepare_quit(&mut self, show: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if tab.read(cx).closing() {
                tab.update(cx, |t, cx| t.cancel_close(cx));
            }
        }
        if let Some(ix) = show {
            self.tabs[ix].update(cx, |t, cx| t.must_wait(cx));
            self.activate(ix, window, cx);
        }
    }

    /// Shows the first tab with an open transaction or a save under way, which
    /// says so; false if none has.
    pub fn show_unfinished(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let held = self.tabs.iter().position(|t| t.update(cx, |t, cx| t.must_stay(cx)));
        if let Some(ix) = held {
            self.activate(ix, window, cx);
        }
        held.is_some()
    }

    /// Asks the shell to close this connection once its edits are safe.
    pub fn close_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_replace(window, cx) {
            cx.emit(Back);
        }
    }

    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else { return };
        // A tab with unsaved edits, an open transaction or a script that can't be
        // written stays open and says why.
        if tab.update(cx, |t, cx| t.must_stay(cx) || t.unsaved(cx) || !t.flush_script(cx)) {
            return self.activate(ix, window, cx);
        }
        self.drop_tab(ix, window, cx);
    }

    fn drop_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        // Dropping the tab closes its connection. An empty script goes with it.
        let tab = self.tabs.remove(ix);
        tab.update(cx, |t, cx| {
            if t.sql(cx).trim().is_empty()
                && let Some(path) = t.detach_script()
            {
                let _ = std::fs::remove_file(path);
            }
        });
        self.remember_tabs(cx);
        if self.tabs.is_empty() {
            self.open(vec![Opening::Query { sql: String::new(), run: false }], window, cx);
        }
        let next = if ix < self.active || self.active >= self.tabs.len() { self.active.saturating_sub(1) } else { self.active };
        self.activate(next, window, cx);
    }

    fn cycle(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.tabs.len() as isize;
        if n > 0 {
            self.activate((self.active as isize + by).rem_euclid(n) as usize, window, cx);
        }
    }
}

impl Workspace {
    /// Schema, History and Scripts, with a switch when there's more than the schema.
    /// `top`: the editor's tab header's height, so the switch lines up with it.
    fn render_side(&self, top: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let mut sides = vec![(Side::Schema, "Schema", self.sidebar.clone().into_any_element())];
        if let Some(history) = &self.history {
            sides.push((Side::History, "History", history.clone().into_any_element()));
        }
        if let Some((_, scripts)) = &self.scripts {
            sides.push((Side::Scripts, "Scripts", scripts.clone().into_any_element()));
        }
        if sides.len() == 1 {
            return sides.pop().unwrap().2;
        }
        let selected = sides.iter().position(|(s, ..)| *s == self.side).unwrap_or(0);
        let kinds: Vec<Side> = sides.iter().map(|(s, ..)| *s).collect();
        let switch = TabBar::new("side")
            .segmented()
            .small()
            .w_full()
            .selected_index(selected)
            .on_click(cx.listener(move |this, ix: &usize, _, cx| this.show(kinds[*ix], cx)))
            .children(sides.iter().map(|(_, label, _)| Tab::new().label(*label).flex_1()));
        let body = sides.into_iter().nth(selected).map(|(.., el)| el);
        v_flex()
            .size_full()
            // Level with the editor's tabs, which sit at the bottom of the header;
            // a sidebar dragged too narrow for the labels clips the switch.
            .child(h_flex().flex_shrink_0().h(top).px_2().pb(px(3.)).items_end().overflow_hidden().child(switch))
            .child(div().flex_1().min_h_0().children(body))
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_bar = TabBar::new("tabs")
            .underline()
            .small()
            .when(!self.diagram_shown, |bar| bar.selected_index(self.active))
            .on_click(cx.listener(|this, ix: &usize, window, cx| this.activate(*ix, window, cx)))
            .children(self.tabs.iter().enumerate().map(|(i, tab)| {
                Tab::new()
                    .label(tab.read(cx).title())
                    // Middle click closes, as in browsers and editors.
                    .on_mouse_down(MouseButton::Middle, cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close(i, window, cx);
                    }))
                    .suffix(
                    Button::new(("close-tab", i))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .accessibility_label("Close tab")
                        .on_click(cx.listener(move |this, _, window, cx| this.close(i, window, cx))),
                )
            }));
        let tag = self.color.as_deref().and_then(|c| crate::theme::tag(c, cx));
        // The header, under the colour tag when there is one.
        let top = px(if tag.is_some() { HEADER + 3. } else { HEADER });
        let sidebar = v_flex()
            .size_full()
            .bg(cx.theme().sidebar)
            .child(div().flex_1().min_h_0().child(self.render_side(top, cx)));
        let header = h_flex()
            .gap_2()
            .px_3()
            .h(px(HEADER))
            .children(self.databases.as_ref().map(|picker| {
                div().w(px(180.)).child(
                    gpui_kit::component::select::Select::new(picker).small().accessibility_label("Database"),
                )
            }))
            .children(self.switch_error.clone().map(|e| div().text_xs().text_color(cx.theme().danger).child(e)))
            .when(self.session.is_read_only(), |header| {
                header.child(
                    div()
                        .flex_shrink_0()
                        .px_1p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().border)
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Read-only"),
                )
            })
            .child(div().flex_1().min_w_0().overflow_x_hidden().self_end().child(tab_bar))
            .child(
                Button::new("new-tab")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .accessibility_label("New tab")
                    .on_click(cx.listener(|this, _, window, cx| this.open(vec![Opening::Query { sql: String::new(), run: false }], window, cx))),
            );
        let body = match self.tabs.get(self.active) {
            _ if self.diagram_shown && self.diagram.is_some() => div().size_full().children(self.diagram.clone()).into_any_element(),
            Some(tab) => tab.clone().into_any_element(),
            None => div()
                .p_6()
                .text_color(if self.error.is_some() { cx.theme().danger } else { cx.theme().muted_foreground })
                .child(self.error.clone().unwrap_or_else(|| "Connecting…".into()))
                .into_any_element(),
        };
        let main = v_flex()
            .size_full()
            .when_some(tag, |main, color| main.child(div().flex_shrink_0().h(px(3.)).bg(color)))
            .child(header)
            .when_some(self.error.clone().filter(|_| !self.tabs.is_empty()), |el, e| {
                el.child(div().px_2().py_1().text_sm().text_color(cx.theme().danger).child(e))
            })
            .child(div().flex_1().min_h_0().child(body));
        div()
            .size_full()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.open(vec![Opening::Query { sql: String::new(), run: false }], window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| match this.diagram_shown {
                true => this.activate(this.active, window, cx),
                false => this.close(this.active, window, cx),
            }))
            .on_action(cx.listener(|this, _: &ShowDiagram, window, cx| this.show_diagram(window, cx)))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle(1, window, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| this.cycle(-1, window, cx)))
            .on_action(cx.listener(|this, _: &CloseConnection, window, cx| this.close_connection(window, cx)))
            .on_action(cx.listener(|this, _: &ReloadSchema, _, cx| this.sidebar.update(cx, |s, cx| s.reload(cx))))
            .on_action(cx.listener(|this, _: &ShowSchema, _, cx| this.show(Side::Schema, cx)))
            // Only a saved connection has these.
            .when(self.history.is_some(), |el| el.on_action(cx.listener(|this, _: &ShowHistory, _, cx| this.show(Side::History, cx))))
            .when(self.scripts.is_some(), |el| el.on_action(cx.listener(|this, _: &ShowScripts, _, cx| this.show(Side::Scripts, cx))))
            .child(
                h_resizable("workspace-layout")
                    .child(resizable_panel().size(px(240.)).size_range(px(160.)..px(600.)).child(sidebar.into_any_element()))
                    .child(main.into_any_element()),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};
    use yadbc_core::{Session, scripts};

    use super::{Hold, Opening, ScriptEvent, ScriptsPanel, Workspace, contents, quit_hold};

    #[gpui_kit::test]
    fn restored_tabs_open_and_stay_listed_before_they_connect(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("yadbc-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let saved: Vec<_> = (0..12).map(|_| scripts::create(&dir).unwrap()).collect();
        scripts::set_open_tabs(&dir, &saved).unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::fonts::init(Default::default(), cx);
            cx.set_global(crate::vim::Enabled(false));
        });
        let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(Session::Synthetic { rows: 1, cols: 1 }, None, None, None, window, cx));
        cx.run_until_parked();
        workspace.update_in(cx, |w, window, cx| {
            w.tabs.clear();
            w.scripts = Some((dir.clone(), cx.new(|_| ScriptsPanel::new(dir.clone()))));
            w.open(saved.iter().cloned().map(Opening::Script).collect(), window, cx);
            // No connection was made yet: quitting now keeps the list.
            assert_eq!(scripts::open_tabs(&dir), saved);
            assert_eq!(w.tabs.iter().map(|t| t.read(cx).script().unwrap().to_path_buf()).collect::<Vec<_>>(), saved);
            assert_eq!(w.active, saved.len() - 1);
            assert!(w.tabs.iter().all(|t| !t.read(cx).ready()));
        });
        cx.run_until_parked();
        workspace.update(cx, |w, cx| assert!(w.tabs.iter().all(|t| t.read(cx).ready())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn sql_that_cant_be_written_keeps_its_tab(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("yadbc-unwritable-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let script = scripts::create(&dir).unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::fonts::init(Default::default(), cx);
            cx.set_global(crate::vim::Enabled(false));
        });
        let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::new(Session::Synthetic { rows: 1, cols: 1 }, None, None, None, window, cx));
        cx.run_until_parked();
        workspace.update_in(cx, |w, window, cx| {
            w.tabs.clear();
            let panel = cx.new(|_| ScriptsPanel::new(dir.clone()));
            w.scripts = Some((dir.clone(), panel.clone()));
            w.open(vec![Opening::Script(script.clone())], window, cx);
            // The last save left this in the tab, and a folder in the file's place refuses the next.
            w.tabs[0].update(cx, |t, cx| t.attach_script(script.clone(), "older".into(), cx));
            std::fs::remove_file(&script).unwrap();
            std::fs::create_dir(&script).unwrap();
            let tab = w.tabs[0].clone();
            w.close(0, window, cx);
            assert!(w.tabs == [tab.clone()], "still open");
            w.on_script_event(&panel, &ScriptEvent::Rename(script.clone(), "renamed".into()), window, cx);
            assert_eq!(tab.read(cx).script(), Some(script.as_path()));
            assert!(!tab.update(cx, |t, cx| t.flush_script(cx)), "still unsaved");
            std::fs::remove_dir(&script).unwrap();
            w.close(0, window, cx);
            assert!(w.tabs != [tab]);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quitting_waits_for_writes_even_with_a_transaction_elsewhere() {
        let tx = Some(Hold::Transaction);
        let write = Some(Hold::Write);
        assert_eq!(quit_hold([None, tx, write].into_iter()), Some((2, Hold::Write)));
        assert_eq!(quit_hold([write, tx].into_iter()), Some((0, Hold::Write)));
        assert_eq!(quit_hold([None, tx, tx].into_iter()), Some((1, Hold::Transaction)));
        assert_eq!(quit_hold([None].into_iter()), None);
    }

    #[test]
    fn sql_reaches_the_tab_even_without_a_script() {
        let dir = std::env::temp_dir().join(format!("yadbc-tab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let query = Opening::Query { sql: "select 1".into(), run: false };
        let saved = contents(&query, Some(&dir.join("scripts")));
        assert_eq!(std::fs::read_to_string(saved.script.unwrap()).unwrap(), "select 1");
        assert_eq!((saved.text.as_deref(), saved.error), (Some("select 1"), None));
        // A file where the folder should be: no script can be made.
        std::fs::write(dir.join("file"), "").unwrap();
        let unsaved = contents(&query, Some(&dir.join("file")));
        assert_eq!((unsaved.text.as_deref(), unsaved.script), (Some("select 1"), None));
        assert!(unsaved.error.unwrap().contains("isn't saved"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
