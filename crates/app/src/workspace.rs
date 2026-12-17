//! A connected database: the schema sidebar and a tab per query or table.
//! Each tab has its own connection, so a slow or paused query in one tab never
//! holds up another, and Cancel only reaches its own tab's query.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::connections::Session;

use crate::query_view::QueryView;
use crate::schema_tree::{OpenTable, SchemaTree};

actions!(yadbc, [NewTab, CloseTab, NextTab, PrevTab]);

const CONTEXT: &str = "Workspace";

pub fn bind_keys(cx: &mut App) {
    let mac = cfg!(target_os = "macos");
    cx.bind_keys([
        KeyBinding::new(if mac { "cmd-t" } else { "ctrl-t" }, NewTab, Some(CONTEXT)),
        KeyBinding::new(if mac { "cmd-w" } else { "ctrl-w" }, CloseTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-tab", NextTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some(CONTEXT)),
    ]);
}

/// Asks the shell to go back to the connections screen.
pub struct Back;

/// What a new tab starts with.
enum Opening {
    Sql(Option<String>),
    Table { schema: String, table: String },
}

pub struct Workspace {
    /// The sidebar's connection; tabs get their own, forked from it.
    session: Session,
    name: SharedString,
    sidebar: Entity<SchemaTree>,
    tabs: Vec<Entity<QueryView>>,
    active: usize,
    /// Tabs numbered "Query 1", "Query 2"…
    queries_opened: usize,
    /// Why the last tab couldn't open.
    error: Option<String>,
    _opening: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Back> for Workspace {}

impl Workspace {
    pub fn new(session: Session, name: SharedString, sql: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sidebar = cx.new(|cx| SchemaTree::new(session.clone(), window, cx));
        let open_table = cx.subscribe_in(&sidebar, window, |this, _, ev: &OpenTable, window, cx| {
            // A table already open in a tab: go there.
            match this.tabs.iter().position(|t| t.read(cx).browses(&ev.schema, &ev.table)) {
                Some(i) => this.activate(i, window, cx),
                None => this.open(Opening::Table { schema: ev.schema.clone(), table: ev.table.clone() }, window, cx),
            }
        });
        let mut this = Self {
            session,
            name,
            sidebar,
            tabs: vec![],
            active: 0,
            queries_opened: 0,
            error: None,
            _opening: vec![],
            _subscriptions: vec![open_table],
        };
        this.open(Opening::Sql(sql), window, cx);
        this
    }

    /// Opens a tab once its connection is ready.
    fn open(&mut self, what: Opening, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let session = session.fork().await;
            let _ = this.update_in(cx, |this, window, cx| {
                let session = match session {
                    Ok(session) => session,
                    Err(e) => {
                        this.error = Some(format!("Couldn't open a tab: {e}"));
                        return cx.notify();
                    }
                };
                let sidebar = this.sidebar.clone();
                let title = match &what {
                    Opening::Table { table, .. } => table.clone(),
                    Opening::Sql(_) => {
                        this.queries_opened += 1;
                        format!("Query {}", this.queries_opened)
                    }
                };
                let tab = cx.new(|cx| {
                    let mut view = QueryView::new(session, sidebar, title.into(), window, cx);
                    match what {
                        Opening::Sql(Some(sql)) => view.run_sql(sql, window, cx),
                        Opening::Sql(None) => {}
                        Opening::Table { schema, table } => view.open_table(&schema, &table, window, cx),
                    }
                    view
                });
                // Tab titles follow what the tab shows.
                this._subscriptions.push(cx.observe(&tab, |_, _, cx| cx.notify()));
                this.tabs.push(tab);
                this.error = None;
                this.activate(this.tabs.len() - 1, window, cx);
            });
        });
        self._opening.retain(|t| !t.is_ready());
        self._opening.push(task);
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = ix.min(self.tabs.len().saturating_sub(1));
        if let Some(tab) = self.tabs.get(self.active) {
            tab.update(cx, |t, cx| t.focus_editor(window, cx));
        }
        cx.notify();
    }

    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else { return };
        // A tab with unsaved edits stays open and says why.
        if tab.update(cx, |t, cx| t.unsaved(cx)) {
            return self.activate(ix, window, cx);
        }
        // Dropping the tab closes its connection.
        self.tabs.remove(ix);
        if self.tabs.is_empty() {
            self.open(Opening::Sql(None), window, cx);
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

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_bar = TabBar::new("tabs")
            .small()
            .selected_index(self.active)
            .on_click(cx.listener(|this, ix: &usize, window, cx| this.activate(*ix, window, cx)))
            .children(self.tabs.iter().enumerate().map(|(i, tab)| {
                Tab::new().label(tab.read(cx).title()).suffix(
                    Button::new(("close-tab", i))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .accessibility_label("Close tab")
                        .on_click(cx.listener(move |this, _, window, cx| this.close(i, window, cx))),
                )
            }));
        let header = h_flex()
            .gap_2()
            .px_2()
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
            .child(div().text_color(cx.theme().muted_foreground).child(self.name.clone()))
            .child(div().flex_1().min_w_0().overflow_x_hidden().child(tab_bar))
            .child(
                Button::new("new-tab")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .accessibility_label("New tab")
                    .on_click(cx.listener(|this, _, window, cx| this.open(Opening::Sql(None), window, cx))),
            );
        let body = match self.tabs.get(self.active) {
            Some(tab) => tab.clone().into_any_element(),
            None => div()
                .p_6()
                .text_color(if self.error.is_some() { cx.theme().danger } else { cx.theme().muted_foreground })
                .child(self.error.clone().unwrap_or_else(|| "Connecting…".into()))
                .into_any_element(),
        };
        let main = v_flex()
            .size_full()
            .child(header)
            .when_some(self.error.clone().filter(|_| !self.tabs.is_empty()), |el, e| {
                el.child(div().px_2().py_1().text_sm().text_color(cx.theme().danger).child(e))
            })
            .child(div().flex_1().min_h_0().child(body));
        div()
            .size_full()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.open(Opening::Sql(None), window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| this.close(this.active, window, cx)))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle(1, window, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| this.cycle(-1, window, cx)))
            .child(
                h_resizable("workspace-layout")
                    .child(resizable_panel().size(px(280.)).size_range(px(160.)..px(600.)).child(self.sidebar.clone()))
                    .child(main.into_any_element()),
            )
    }
}
