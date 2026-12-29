// Release builds on Windows open no console window next to the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod changes;
mod compare_results;
mod compare_schemas;
mod diagram;
mod completions;
mod connection_form;
mod connection_list;
mod connection_url;
mod connections_view;
mod fonts;
mod history_panel;
mod import_connections;
mod open_connections;
mod palette;
mod proposals;
mod proposals_view;
mod query_view;
mod quick_open;
mod schema_tree;
mod scripts_panel;
mod settings_view;
mod theme;
mod update_bar;
mod vim;
mod workspace;

use connections_view::{Connected, ConnectionsView};
use settings_view::SettingsView;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::sync::Arc;

use history_panel::Recorder;
use proposals::Desk;
use proposals_view::{ProposalEvent, ProposalsView};
use workspace::{Back, Workspace};
use yadbc_core::access::{self, Access};
use yadbc_core::connections::Connection;
use yadbc_core::handoff::{self, Delivery};
use yadbc_core::proposals::{Proposal, State, Version};
use yadbc_core::history::{self, History};
use yadbc_core::{connections, settings};
use yadbc_core::Pg;
use yadbc_core::Session;

/// gpui-kit's assets, plus the few Lucide icons it doesn't embed.
struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        let ours: Option<&'static [u8]> = match path {
            "icons/table.svg" => Some(include_bytes!("../assets/icons/table.svg")),
            "icons/eye.svg" => Some(include_bytes!("../assets/icons/eye.svg")),
            "icons/layers.svg" => Some(include_bytes!("../assets/icons/layers.svg")),
            "icons/server.svg" => Some(include_bytes!("../assets/icons/server.svg")),
            "icons/key-round.svg" => Some(include_bytes!("../assets/icons/key-round.svg")),
            "icons/dot.svg" => Some(include_bytes!("../assets/icons/dot.svg")),
            "icons/list.svg" => Some(include_bytes!("../assets/icons/list.svg")),
            "icons/pin.svg" => Some(include_bytes!("../assets/icons/pin.svg")),
            "icons/link.svg" => Some(include_bytes!("../assets/icons/link.svg")),
            "icons/workflow.svg" => Some(include_bytes!("../assets/icons/workflow.svg")),
            "icons/zap.svg" => Some(include_bytes!("../assets/icons/zap.svg")),
            "icons/square-function.svg" => Some(include_bytes!("../assets/icons/square-function.svg")),
            "icons/file-code.svg" => Some(include_bytes!("../assets/icons/file-code.svg")),
            "icons/database.svg" => Some(include_bytes!("../assets/icons/database.svg")),
            "icons/clock.svg" => Some(include_bytes!("../assets/icons/clock.svg")),
            "icons/settings.svg" => Some(include_bytes!("../assets/icons/settings.svg")),
            _ => None,
        };
        match ours {
            Some(bytes) => Ok(Some(bytes.into())),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

actions!(yadbc, [OpenSettings, ReviewProposals, CompareResults, CompareSchemas]);
// ⌘1…9 (Alt+1…9 elsewhere): switch to that open connection.
#[derive(Clone, PartialEq, Action)]
#[action(namespace = yadbc, no_json)]
struct SwitchConnection(usize);

/// An error the user should be able to find later: printed, and kept in the
/// app log that Settings shows.
pub fn report(message: impl AsRef<str>) {
    let message = message.as_ref();
    eprintln!("{message}");
    let _ = yadbc_core::log::append(&yadbc_core::log::path("app"), yadbc_core::history::now(), message);
}

/// A button that opens Settings, at the end of the connection strip.
pub fn settings_button(id: &'static str) -> impl IntoElement {
    use gpui_kit::component::button::{Button, ButtonVariants as _};
    use gpui_kit::component::{Icon, Sizable as _};
    Button::new(id)
        .ghost()
        .small()
        .icon(Icon::empty().path("icons/settings.svg"))
        .accessibility_label("Settings")
        .tooltip(if cfg!(target_os = "macos") { "Settings (⌘,)" } else { "Settings (Ctrl+,)" })
        .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenSettings), cx))
}

/// The header of a screen shown over the workspace, with the way back.
pub fn tool_header(title: &'static str, close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static, cx: &App) -> impl IntoElement {
    use gpui_kit::component::button::{Button, ButtonVariants as _};
    use gpui_kit::component::{IconName, Sizable as _, h_flex};
    h_flex()
        .gap_1()
        .px_2()
        .h(px(36.))
        .flex_shrink_0()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(Button::new("close-tool").ghost().small().icon(IconName::ArrowLeft).accessibility_label(format!("Close {}", title.to_lowercase())).tooltip("Back (Esc)").on_click(close))
        .child(div().font_weight(FontWeight::MEDIUM).child(title))
}

/// The connection strip's height; on macOS, the title bar's.
const STRIP_HEIGHT: f32 = 40.;

enum Screen {
    /// Picking a connection to open: at start, after closing the last one, or from +.
    Connections(Entity<ConnectionsView>),
    /// The active open connection's workspace; `open` isn't empty.
    Query,
    /// Only while a command-line connection is being opened, or if it fails.
    Message(SharedString),
}

/// An open connection: its workspace and what its chip in the strip shows.
struct Open {
    workspace: Entity<Workspace>,
    name: SharedString,
    color: Option<String>,
    engine: &'static str,
    /// The original session knows the default even when the saved database is blank.
    initial_database: Option<String>,
    /// The database switched to; `None` for the connection's own.
    database: Option<SharedString>,
    /// The saved connection it came from; `None` for one from the command line.
    saved: Option<yadbc_core::connections::Connection>,
    _subscriptions: [Subscription; 3],
}

impl Open {
    /// The database it's on; empty for MySQL, whose schemas already name it.
    fn database_name(&self) -> String {
        let saved = || self.saved.as_ref().filter(|c| c.kind.server().is_none()).and_then(|c| c.database(None));
        self.database.as_ref().map(ToString::to_string).or(self.initial_database.clone()).or_else(saved).unwrap_or_default()
    }

    /// Its connection, with its group, and database, to tell it from the others.
    fn place(&self, saved: &connections::Saved) -> String {
        [palette::connection_name(&self.name, self.saved.as_ref(), saved), self.database_name()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" / ")
    }
}

/// A screen that works across the open connections, shown over them.
enum Tool {
    Results(Entity<compare_results::CompareResults>),
    Schemas(Entity<compare_schemas::CompareSchemas>),
}

const CLOSED: &str = "the connection was closed.";

/// Holds the open connections and whichever screen is showing.
struct Shell {
    screen: Screen,
    /// Every open connection, in the strip's order. Each keeps its tabs while another shows.
    open: Vec<Open>,
    /// Which of `open` shows when the screen is `Query`.
    active: usize,
    /// `None` if the history file couldn't be opened; queries still run.
    history: Option<Arc<History>>,
    /// The connections screen's.
    _subscription: Option<Subscription>,
    /// Shown over the screen, which keeps running beneath.
    settings: Option<(Entity<SettingsView>, Subscription)>,
    /// Holds focus when nothing in a screen does, so app-wide keys like Ctrl+, still arrive.
    focus: FocusHandle,
    /// What agents proposed; `None` until the file is open, and if it can't be.
    desk: Option<Arc<Desk>>,
    /// As last read, pending ones first.
    proposals: Arc<[Proposal]>,
    /// The version of those.
    seen: Option<Version>,
    /// Shown over the screen, as Settings is.
    review: Option<(Entity<ProposalsView>, Subscription)>,
    /// The same, until another connection or screen shows.
    tool: Option<(Tool, Vec<Subscription>)>,
    /// What became of SQL an agent sent, or why a connection wasn't replaced.
    notice: Option<SharedString>,
    /// Quitting stopped for an open transaction.
    quit_held: bool,
    /// A newer release, from the check update_bar runs.
    update: Option<update_bar::Update>,
    /// The version Later dismissed, not offered again until the app restarts.
    dismissed_update: Option<String>,
}

/// The engine, as the strip names it.
fn engine(session: &Session) -> &'static str {
    match session {
        Session::Pg(_) => "pg",
        Session::Mysql(_) => "mysql",
        Session::Sqlite(_) => "sqlite",
        Session::Synthetic { .. } => "synthetic",
    }
}

/// The open connections as the MCP server sees them: only those still on the
/// connection saved now.
fn published(open: Vec<(Connection, handoff::Open)>, saved: &Result<Vec<(Connection, Access)>, String>) -> Vec<handoff::Open> {
    let saved = saved.as_deref().unwrap_or_default();
    open.into_iter().filter(|(c, _)| open_connections::still_saved(c, saved.iter().map(|(c, _)| c))).map(|(_, open)| open).collect()
}

impl Shell {
    /// Checks every second for SQL agents sent through the MCP server, and
    /// tells the server which connections are open.
    fn watch_inbox(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let desk = cx
                .background_executor()
                .spawn(async {
                    Desk::open(&yadbc_core::proposals::default_path(), yadbc_core::log::path("mcp"), connections::default_path(), settings::default_path())
                })
                .await;
            let _ = this.update(cx, |this, _| this.desk = desk.map_err(|e| report(format!("agent proposals are off: {e}"))).ok().map(Arc::new));
            loop {
                let Ok((open, desk, seen)) = this.update(cx, |this, _| (this.open_saved(), this.desk.clone(), this.seen)) else { break };
                let (arrived, changed, notice) = cx
                    .background_executor()
                    .spawn(async move {
                        let inbox = handoff::inbox();
                        let saved = access::saved(&connections::default_path(), &settings::default_path());
                        // Failing that, the server sees nothing open and asks
                        // for a connection by name: nothing is lost.
                        if let Err(e) = handoff::publish_open(&inbox, &published(open, &saved)) {
                            eprintln!("couldn't list the open connections for agents: {e}");
                        }
                        // Without the file, notes wait for a start that can open it.
                        let Some(desk) = desk else { return (false, None, None) };
                        let (mut arrived, mut notice) = (false, None);
                        for (path, note) in handoff::pending(&inbox) {
                            match handoff::delivery(&note.connection, &saved) {
                                Delivery::Deliver(_) => match desk.receive(&path, &note) {
                                    Ok(new) => arrived |= new,
                                    Err(e) => eprintln!("couldn't keep SQL an agent sent: {e}"),
                                },
                                Delivery::Discard(conn) => {
                                    if std::fs::remove_file(&path).is_ok() {
                                        desk.discarded(&note);
                                        notice = Some(match conn {
                                            Some(c) => format!("Agent SQL discarded. Agents are disabled on “{}”.", c.name),
                                            None => "Agent SQL discarded. Connection deleted.".into(),
                                        });
                                    }
                                }
                                Delivery::Keep => {}
                            }
                        }
                        let changed = desk.changed(seen).unwrap_or_else(|e| {
                            eprintln!("couldn't read the agent proposals: {e}");
                            None
                        });
                        (arrived, changed, notice)
                    })
                    .await;
                let alive = this.update_in(cx, |this, window, cx| {
                    if let Some(notice) = notice {
                        this.notice = Some(notice.into());
                        cx.notify();
                    }
                    if let Some(changed) = changed {
                        this.show_proposals(changed, window, cx);
                    }
                    if arrived {
                        window.activate_window();
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
            }
        })
        .detach();
    }

    /// The open connections that came from a saved one, as they were then;
    /// ones from the command line have no id.
    fn open_saved(&self) -> Vec<(Connection, handoff::Open)> {
        let showing = matches!(self.screen, Screen::Query).then_some(self.active);
        self.open
            .iter()
            .enumerate()
            .filter_map(|(i, o)| {
                let conn = o.saved.clone()?;
                let open = handoff::Open { id: conn.id.clone(), database: o.database.as_ref().map(ToString::to_string), active: showing == Some(i), target: Some(conn.fingerprint()) };
                Some((conn, open))
            })
            .collect()
    }

    fn show_proposals(&mut self, (version, items): (Version, Vec<Proposal>), window: &mut Window, cx: &mut Context<Self>) {
        (self.seen, self.proposals) = (Some(version), items.into());
        if let Some((view, _)) = &self.review {
            view.update(cx, |v, cx| v.set_items(self.proposals.clone(), window, cx));
        }
        cx.notify();
    }

    fn open_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.review.is_some() {
            return;
        }
        let view = cx.new(|cx| ProposalsView::new(self.proposals.clone(), window, cx));
        let before = window.focused(cx);
        let events = cx.subscribe_in(&view, window, move |this, _, ev: &ProposalEvent, window, cx| match ev {
            ProposalEvent::Close => {
                this.review = None;
                before.as_ref().unwrap_or(&this.focus).focus(window, cx);
                cx.notify();
            }
            ProposalEvent::Approve(p) => this.approve(p.clone(), window, cx),
            ProposalEvent::Open(p) => this.open_proposal(p.clone(), window, cx),
            ProposalEvent::Decline(p) => {
                let (Some(desk), p) = (this.desk.clone(), p.clone()) else { return };
                cx.spawn_in(window, async move |this, cx| {
                    let result = cx.background_executor().spawn(async move { desk.decline(&p) }).await;
                    let _ = this.update_in(cx, |this, window, cx| this.review_done(result, window, cx));
                })
                .detach();
            }
        });
        view.read(cx).focus_handle(cx).focus(window, cx);
        self.review = Some((view, events));
        cx.notify();
    }

    /// Ends the review screen's action, with why when it did nothing.
    fn review_done(&mut self, result: Result<(), String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((view, _)) = &self.review {
            view.update(cx, |v, cx| match result {
                Ok(()) => {
                    v.busy = false;
                    cx.notify();
                }
                Err(why) => v.failed(why, cx),
            });
        }
        // Without waiting for the next check.
        let (Some(desk), seen) = (self.desk.clone(), self.seen) else { return };
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Some(changed)) = cx.background_executor().spawn(async move { desk.changed(seen) }).await {
                let _ = this.update_in(cx, |this, window, cx| this.show_proposals(changed, window, cx));
            }
        })
        .detach();
    }

    /// Where `p` would run: the open workspace of its connection.
    fn place_of(&self, p: &Proposal) -> Option<(Entity<Workspace>, proposals::Place)> {
        let open = self.open.iter().find(|o| o.saved.as_ref().is_some_and(|c| c.id == p.connection))?;
        let connection = open.saved.clone()?;
        let database = open.database.as_ref().map(ToString::to_string);
        Some((open.workspace.clone(), proposals::Place { open: handoff::Open { id: connection.id.clone(), database, active: false, target: None }, connection }))
    }

    /// Runs `p` in a new tab of its connection. The tab connects first, so the
    /// checks come right before the run and a failed connection uses up nothing.
    fn approve(&mut self, p: Proposal, window: &mut Window, cx: &mut Context<Self>) {
        let Some(desk) = self.desk.clone() else { return };
        let (workspace, place) = self.place_of(&p).unzip();
        let session = workspace.as_ref().map(|w| w.read(cx).session());
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let session = match session {
                        Some(session) => session.fork().await,
                        // Refused for having no place before this is looked at.
                        None => Err("it isn't open".into()),
                    };
                    proposals::approve(&desk, &p, place.as_ref(), session)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let result = result.and_then(|(session, approved)| {
                    // Closed, or switched to another database, meanwhile: dropping
                    // the approval notes that it didn't run.
                    let ix = workspace.and_then(|w| this.index_of(&w)).ok_or("The connection was closed, so nothing ran.")?;
                    this.review = None;
                    this.open[ix].workspace.update(cx, |w, cx| w.run_approved(session, approved, window, cx));
                    this.activate(ix, window, cx);
                    Ok(())
                });
                this.review_done(result, window, cx);
            });
        })
        .detach();
    }

    /// Puts `p`'s SQL in its connection's editor, not run: a new tab when it's
    /// open, else its latest script, which opens on connecting.
    fn open_proposal(&mut self, p: Proposal, window: &mut Window, cx: &mut Context<Self>) {
        let Some(desk) = self.desk.clone() else { return };
        let (workspace, place) = self.place_of(&p).unzip();
        let text = handoff::entry(&p.client, p.title.as_deref(), &p.sql);
        cx.spawn_in(window, async move |this, cx| {
            let background = cx.background_executor().clone();
            let refusal = background.spawn({
                let (desk, p) = (desk.clone(), p.clone());
                async move { desk.open_refusal(&p, place.as_ref()) }
            });
            let result = match (refusal.await, &workspace) {
                (Some(why), _) => Err(why),
                (None, Some(workspace)) => {
                    let opening = this.update_in(cx, |this, window, cx| {
                        let ix = this.index_of(workspace)?;
                        Some(this.open[ix].workspace.update(cx, |w, cx| w.open_sql(text, window, cx)))
                    });
                    let mut put = match opening {
                        Ok(Some(opening)) => opening.await,
                        _ => Err(CLOSED.into()),
                    };
                    // Closed while its tab connected: the tab went with it.
                    if !this.update(cx, |this, _| this.index_of(workspace).is_some()).unwrap_or(false) {
                        put = Err(CLOSED.into());
                    }
                    background.spawn(async move { desk.opened(&p, put) }).await.map(|()| None)
                }
                (None, None) => {
                    let add = async move {
                        let script = handoff::append_to_latest(&yadbc_core::scripts::dir(&p.connection), &text);
                        let notice = script.as_ref().ok().map(|path| format!("Agent SQL saved to “{}” on {}. Connect to edit.", yadbc_core::scripts::name(path), p.name()));
                        desk.opened(&p, script.map(|_| ())).map(|()| notice)
                    };
                    background.spawn(add).await
                }
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let result = result.map(|notice| {
                    this.review = None;
                    if let Some(notice) = notice {
                        this.notice = Some(notice.into());
                        this.focus.focus(window, cx);
                    } else if let Some(ix) = workspace.and_then(|w| this.index_of(&w)) {
                        this.activate(ix, window, cx);
                    }
                    cx.notify();
                });
                this.review_done(result, window, cx);
            });
        })
        .detach();
    }

    /// Compares the result on screen with another one that's loaded.
    fn compare_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = connections::load(&connections::default_path()).unwrap_or_default();
        let (mut sources, mut current) = (vec![], None);
        for (i, open) in self.open.iter().enumerate() {
            let (results, shown) = open.workspace.read(cx).results(&open.place(&saved), cx);
            if i == self.active {
                current = shown.map(|n| sources.len() + n);
            }
            sources.extend(results);
        }
        if sources.is_empty() {
            self.notice = Some("No results to compare. Run a query first.".into());
            return cx.notify();
        }
        let view = cx.new(|cx| compare_results::CompareResults::new(sources, current.unwrap_or(0), window, cx));
        let before = window.focused(cx);
        let close = cx.subscribe_in(&view, window, move |this, _, _: &compare_results::Close, window, cx| {
            this.tool = None;
            before.as_ref().unwrap_or(&this.focus).focus(window, cx);
            cx.notify();
        });
        view.read(cx).focus_handle(cx).focus(window, cx);
        (self.tool, self.review) = (Some((Tool::Results(view), vec![close])), None);
        cx.notify();
    }

    /// The schemas of the open connections, which of them is the active
    /// connection's first, and whether more are still loading.
    fn schema_places(&self, cx: &App) -> (Vec<compare_schemas::Place>, Option<usize>, bool) {
        let saved = connections::load(&connections::default_path()).unwrap_or_default();
        let (mut places, mut current, mut loading) = (vec![], None, false);
        for (i, open) in self.open.iter().enumerate() {
            let workspace = open.workspace.read(cx);
            let (place, session) = (open.place(&saved), workspace.session());
            loading |= workspace.loading_schema(cx).is_some();
            let names = workspace.schema_names(cx);
            if i == self.active && !names.is_empty() {
                current = Some(places.len());
            }
            places.extend(names.into_iter().map(|schema| compare_schemas::Place {
                workspace: open.workspace.downgrade(),
                session: session.clone(),
                // The schema first, as a narrow picker cuts the end. SQLite's only one says nothing.
                name: if session.dialect().schemas { format!("{schema} · {place}") } else { place.clone() }.into(),
                id: (open.workspace.entity_id(), schema),
            }));
        }
        (places, current, loading)
    }

    /// Compares two schemas of the open connections, starting from this one's.
    fn compare_schemas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use compare_schemas::SchemasEvent;
        let (places, current, loading) = self.schema_places(cx);
        let view = cx.new(|cx| compare_schemas::CompareSchemas::new(places, current, loading, window, cx));
        let before = window.focused(cx);
        let mut subscriptions = vec![cx.subscribe_in(&view, window, move |this, _, ev: &SchemasEvent, window, cx| match ev {
            SchemasEvent::Close => {
                this.tool = None;
                before.as_ref().unwrap_or(&this.focus).focus(window, cx);
                cx.notify();
            }
            SchemasEvent::Open { workspace, sql } => this.open_script(workspace.clone(), sql.clone(), window, cx),
        })];
        for schema in self.open.iter().filter_map(|o| o.workspace.read(cx).loading_schema(cx)).collect::<Vec<_>>() {
            let view = view.downgrade();
            subscriptions.push(cx.observe_in(&schema, window, move |this, _, window, cx| {
                let (places, _, loading) = this.schema_places(cx);
                let _ = view.update(cx, |v, cx| v.set_places(places, loading, window, cx));
            }));
        }
        view.read(cx).focus_handle(cx).focus(window, cx);
        (self.tool, self.review) = (Some((Tool::Schemas(view), subscriptions)), None);
        cx.notify();
    }

    /// Shows `sql` in a new tab of `workspace`, not run.
    fn open_script(&mut self, workspace: WeakEntity<Workspace>, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some((ix, workspace)) = workspace.upgrade().and_then(|w| Some((self.index_of(&w)?, w))) else {
            self.notice = Some("Nothing opened. The target's connection was closed.".into());
            return cx.notify();
        };
        self.activate(ix, window, cx);
        let opening = workspace.update(cx, |w, cx| w.open_sql(sql, window, cx));
        cx.spawn(async move |this, cx| {
            if let Err(e) = opening.await {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(format!("The script didn't open: {e}").into());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((view, _)) = &self.settings {
            view.update(cx, |v, cx| v.reload(cx));
            return;
        }
        let view = cx.new(|cx| SettingsView::new(self.history.clone(), window, cx));
        // Focus goes back where it was, so the screen's keys keep working.
        let before = window.focused(cx);
        let close = cx.subscribe_in(&view, window, move |this, _, _: &settings_view::Close, window, cx| {
            this.settings = None;
            if let Screen::Connections(view) = &this.screen {
                view.update(cx, |v, cx| v.refresh_access(cx));
            }
            before.as_ref().unwrap_or(&this.focus).focus(window, cx);
            cx.notify();
        });
        view.read(cx).focus_handle(cx).focus(window, cx);
        self.settings = Some((view, close));
        cx.notify();
    }

    fn show_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.new(|cx| ConnectionsView::new(window, cx));
        self._subscription = Some(cx.subscribe_in(&view, window, |this, _, ev: &Connected, window, cx| {
            this.add(ev.session.clone(), ev.connection.name.clone().into(), None, Some(ev.connection.clone()), window, cx);
        }));
        (self.review, self.tool) = (None, None);
        self.screen = Screen::Connections(view);
        cx.notify();
    }

    /// Reuse an open workspace only while its saved settings still match.
    fn add(
        &mut self,
        session: Session,
        name: SharedString,
        sql: Option<String>,
        saved: Option<yadbc_core::connections::Connection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use open_connections::Destination;
        let destination = open_connections::destination(self.open.iter().map(|o| o.saved.as_ref()), saved.as_ref());
        let index = match destination {
            Destination::Activate(i) => return self.activate(i, window, cx),
            Destination::Replace(i) => {
                if !self.open[i].workspace.update(cx, |w, cx| w.can_replace(window, cx)) {
                    self.notice = Some("Previous connection still active. Finish pending edits or transactions, then reconnect.".into());
                    return self.activate(i, window, cx);
                }
                self.open[i] = self.new_open(session, name, sql, saved, window, cx);
                i
            }
            Destination::New => {
                let open = self.new_open(session, name, sql, saved, window, cx);
                self.open.push(open);
                self.open.len() - 1
            }
        };
        self.activate(index, window, cx);
    }

    fn new_open(
        &mut self,
        session: Session,
        name: SharedString,
        sql: Option<String>,
        saved: Option<yadbc_core::connections::Connection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Open {
        // History and scripts belong to a saved connection.
        let recorder = saved.as_ref().zip(self.history.clone()).map(|(c, history)| Recorder { history, connection: c.id.clone() });
        let engine = engine(&session);
        let initial_database = session.database();
        let color = saved.as_ref().and_then(|c| c.color.clone());
        let workspace = cx.new(|cx| Workspace::new(session, sql, saved.clone(), recorder, window, cx));
        let close = cx.subscribe_in(&workspace, window, |this, workspace, _: &Back, window, cx| {
            if let Some(ix) = this.index_of(workspace) {
                this.close(ix, window, cx);
            }
        });
        // Another database on the same server: the same connection, opened again in its place.
        let reopen = cx.subscribe_in(&workspace, window, |this, workspace, ev: &workspace::Reopen, window, cx| {
            let Some(ix) = this.index_of(workspace) else { return };
            let (name, saved) = (this.open[ix].name.clone(), this.open[ix].saved.clone());
            if !workspace.update(cx, |w, cx| w.can_replace(window, cx)) {
                return this.activate(ix, window, cx);
            }
            let mut next = this.new_open(ev.session.clone(), name, None, saved, window, cx);
            next.initial_database = this.open[ix].initial_database.take();
            next.database = open_connections::database_override(next.initial_database.as_deref(), &ev.database).map(Into::into);
            this.open[ix] = next;
            this.activate(ix, window, cx);
        });
        let guard = cx.observe(&workspace, |this, workspace, cx| {
            if this.quit_held && (workspace.read(cx).closing_tab(cx) || !matches!(this.quit_hold(cx), Some((_, workspace::Hold::Transaction)))) {
                this.quit_held = false;
                cx.notify();
            }
        });
        Open { workspace, name, color, engine, initial_database, database: None, saved, _subscriptions: [close, reopen, guard] }
    }

    fn quit_hold(&self, cx: &App) -> Option<(usize, workspace::Hold)> {
        workspace::quit_hold(self.open.iter().map(|o| o.workspace.read(cx).quit_hold(cx).map(|(_, hold)| hold)))
    }

    /// Whether quitting loses no transaction or save; else shows the tab in the way.
    fn can_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((ix, hold)) = self.quit_hold(cx) else { return true };
        self.quit_held = hold == workspace::Hold::Transaction;
        for (i, open) in self.open.iter().enumerate() {
            open.workspace.update(cx, |w, cx| {
                let show = w.quit_hold(cx).filter(|_| i == ix).map(|(tab, _)| tab);
                w.prepare_quit(show, window, cx);
            });
        }
        self.leave_settings(cx);
        self.activate(ix, window, cx);
        false
    }

    /// Closes Settings to show something else: a theme being tried out goes back.
    fn leave_settings(&mut self, cx: &mut Context<Self>) {
        if let Some((settings, _)) = self.settings.take() {
            settings.update(cx, |s, cx| s.discard(cx));
        }
    }

    fn index_of(&self, workspace: &Entity<Workspace>) -> Option<usize> {
        self.open.iter().position(|o| o.workspace == *workspace)
    }

    /// Shows the open connection at `ix`.
    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.open.get(ix) else { return };
        self.active = ix;
        (self.review, self.tool) = (None, None);
        self.screen = Screen::Query;
        self._subscription = None;
        open.workspace.update(cx, |w, cx| w.focus(window, cx));
        cx.notify();
    }

    /// Closes the open connection at `ix`, dropping its tabs and their
    /// connections. The workspace has already checked for unsaved edits.
    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.open.remove(ix);
        match open_connections::after_close(self.active, ix, self.open.len()) {
            Some(next) if matches!(self.screen, Screen::Query) => self.activate(next, window, cx),
            Some(next) => {
                self.active = next;
                cx.notify();
            }
            None => self.show_connections(window, cx),
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match (&self.settings, &self.review, &self.screen) {
            (Some((view, _)), ..) => view.clone().into_any_element(),
            (None, Some((view, _)), _) => view.clone().into_any_element(),
            (None, None, _) if let Some((tool, _)) = &self.tool => match tool {
                Tool::Results(view) => view.clone().into_any_element(),
                Tool::Schemas(view) => view.clone().into_any_element(),
            },
            (None, None, Screen::Connections(view)) => view.clone().into_any_element(),
            (None, None, Screen::Query) => match self.open.get(self.active) {
                Some(open) => open.workspace.clone().into_any_element(),
                None => div().into_any_element(),
            },
            (None, None, Screen::Message(text)) => div().p_6().child(text.clone()).into_any_element(),
        };
        let notice = self.notice.clone().map(|text| {
            use gpui_kit::component::button::{Button, ButtonVariants as _};
            use gpui_kit::component::Sizable as _;
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .bg(cx.theme().secondary)
                .border_b_1()
                .border_color(cx.theme().border)
                .text_sm()
                .child(div().flex_1().child(text))
                .child(Button::new("dismiss-notice").ghost().small().label("Dismiss").on_click(cx.listener(|this, _, _, cx| {
                    this.notice = None;
                    cx.notify();
                })))
        });
        div()
            .flex()
            .flex_col()
            .size_full()
            .track_focus(&self.focus)
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)))
            .when(self.settings.is_none() && self.desk.is_some(), |el| {
                el.on_action(cx.listener(|this, _: &ReviewProposals, window, cx| this.open_review(window, cx)))
            })
            .when(self.settings.is_none() && matches!(self.screen, Screen::Query), |el| {
                el.on_action(cx.listener(|this, _: &CompareResults, window, cx| this.compare_results(window, cx)))
                    .on_action(cx.listener(|this, _: &CompareSchemas, window, cx| this.compare_schemas(window, cx)))
            })
            .on_action(cx.listener(|this, _: &palette::QuickOpen, window, cx| this.open_palette(palette::Mode::Open, window, cx)))
            .on_action(cx.listener(|this, _: &palette::ShowCommands, window, cx| this.open_palette(palette::Mode::Commands, window, cx)))
            .on_action(|_: &palette::ToggleVim, _, cx| vim::toggle(cx))
            // Settings previews and saves themes itself, with its own unsaved draft.
            .when(self.settings.is_none(), |el| {
                el.on_action(cx.listener(|this, _: &palette::ChangeTheme, window, cx| this.open_palette(palette::Mode::Themes, window, cx)))
            })
            // Nothing to do while Settings covers the screen, or already picking one.
            .when(self.settings.is_none() && !matches!(self.screen, Screen::Connections(_)), |el| {
                el.on_action(cx.listener(|this, _: &palette::NewConnection, window, cx| this.show_connections(window, cx)))
            })
            .child(self.render_top(window, cx))
            .children(self.update.as_ref().map(|u| update_bar::render(u, cx)))
            .children(notice)
            .children(self.render_quit_held(cx))
            .child(div().flex_1().min_h_0().child(body))
            .on_action(cx.listener(|this, to: &SwitchConnection, window, cx| this.activate(to.0, window, cx)))
    }
}

/// The key that switches to the `n`th open connection, as tooltips show it.
fn connection_key(n: usize) -> String {
    if cfg!(target_os = "macos") { format!("⌘{n}") } else { format!("Alt+{n}") }
}

/// `text` naming shortcuts with Ctrl, as this system has them: Cmd on macOS.
fn shortcut(text: &str) -> String {
    shortcut_on(cfg!(target_os = "macos"), text)
}

fn shortcut_on(mac: bool, text: &str) -> String {
    if mac { text.replace("Ctrl+", "Cmd+") } else { text.into() }
}

impl Shell {
    fn render_quit_held(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        use gpui_kit::component::{Sizable as _, h_flex};
        if !self.quit_held || !matches!(self.quit_hold(cx), Some((_, workspace::Hold::Transaction))) {
            return None;
        }
        Some(
            h_flex()
                .flex_shrink_0()
                .gap_2()
                .px_3()
                .py_1()
                .bg(cx.theme().warning.opacity(0.15))
                .border_b_1()
                .border_color(cx.theme().border)
                .text_sm()
                .child(div().flex_1().child("Quitting rolls back all open transactions."))
                .child(Button::new("stay").ghost().small().label("Keep open").on_click(cx.listener(|this, _, _, cx| {
                    this.quit_held = false;
                    cx.notify();
                })))
                .child(Button::new("quit-anyway").danger().small().label("Roll back and quit").on_click(cx.listener(|this, _, window, cx| {
                    if matches!(this.quit_hold(cx), Some((_, workspace::Hold::Write))) {
                        this.can_quit(window, cx);
                    } else {
                        cx.quit();
                    }
                }))),
        )
    }

    /// The bar across the top: the connection strip, except while Settings
    /// shows. On macOS it is the window's title bar, beside the traffic lights.
    fn render_top(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let strip = self.settings.is_none().then(|| self.render_strip(window, cx).into_any_element());
        let (bg, border) = (cx.theme().secondary, cx.theme().border);
        if cfg!(target_os = "macos") {
            gpui_kit::component::TitleBar::new().h(px(STRIP_HEIGHT)).bg(bg).border_color(border).children(strip).into_any_element()
        } else {
            div().flex_shrink_0().when(strip.is_some(), |d| d.h(px(STRIP_HEIGHT)).flex().bg(bg).border_b_1().border_color(border)).children(strip).into_any_element()
        }
    }

    /// One chip per open connection, then + to open another. Chips that don't
    /// fit shrink to initials, then go to a "more" menu (see `open_connections::fit`).
    fn render_strip(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
        use gpui_kit::component::{h_flex, Icon, IconName, Sizable as _};
        use open_connections::{Chip, Sizes};

        let active = matches!(self.screen, Screen::Query).then_some(self.active);
        // Text widths are estimated, not measured: close enough to decide when to shrink.
        let labeled: Vec<f32> = self
            .open
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let name = o.name.chars().count() + o.database.as_ref().map_or(0, |d| d.chars().count() + 3);
                44.0 + 7.5 * name as f32 + 6.5 * o.engine.len() as f32 + if active == Some(i) { 28.0 } else { 0.0 }
            })
            .collect();
        let sizes = Sizes { initials: 34.0, more: 84.0, gap: 4.0 };
        // While picking, a "New connection" tab stands where the new one will open.
        let picking = matches!(self.screen, Screen::Connections(_));
        let waiting = match self.proposals.iter().filter(|p| p.state == State::Pending).count() {
            0 => None,
            _ if self.review.is_some() => None,
            n => Some(format!("Proposals ({n})")),
        };
        // Less the + button, the theme and settings buttons, that tab, and on
        // macOS the traffic lights.
        let lights = if cfg!(target_os = "macos") { 80.0 } else { 0.0 };
        let room = f32::from(window.viewport_size().width) - 16.0 - 30.0 - sizes.gap - 68.0 - lights - if waiting.is_some() { 150.0 } else { 0.0 } - if picking { 180.0 } else { 0.0 };
        let chips = open_connections::fit(&labeled, active, sizes, room);

        let theme = cx.theme();
        let (muted, border, background) = (theme.muted_foreground, theme.border, theme.background);
        let dot = |color: Option<Hsla>| div().flex_shrink_0().size(px(8.)).rounded_full().when_some(color, |d, c| d.bg(c)).when(color.is_none(), |d| d.border_1().border_color(muted));
        let mut strip = h_flex().id("connections").flex_1().h_full().min_w_0().px_2().gap_1();
        let mut more = vec![];
        for (i, (open, chip)) in self.open.iter().zip(&chips).enumerate() {
            let color = open.color.as_deref().and_then(|c| theme::tag(c, cx));
            let hint = match i {
                0..=8 => format!("{} · {} ({})", open.name, open.engine, connection_key(i + 1)),
                _ => format!("{} · {}", open.name, open.engine),
            };
            let pick = cx.listener(move |this, _, window, cx| this.activate(i, window, cx));
            strip = match chip {
                Chip::Labeled if active == Some(i) => strip.child(
                    h_flex()
                        .h(px(30.))
                        .max_w(px(260.))
                        .min_w_0()
                        .pl_2p5()
                        .pr_1()
                        .gap_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .bg(background)
                        .child(dot(color))
                        .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(open.name.clone()))
                        .children(open.database.clone().map(|d| div().flex_shrink_0().text_color(muted).child(format!("/ {d}"))))
                        .child(div().text_xs().text_color(muted).child(open.engine))
                        .child(
                            Button::new(("close-connection", i))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .accessibility_label(format!("Close {}", open.name))
                                .tooltip("Close connection")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    // The workspace checks for unsaved edits, then asks to be closed.
                                    let workspace = this.open.get(i).map(|o| o.workspace.clone());
                                    if let Some(w) = workspace {
                                        w.update(cx, |w, cx| w.close_connection(window, cx));
                                    }
                                })),
                        ),
                ),
                Chip::Labeled => strip.child(
                    Button::new(("connection", i))
                        .ghost()
                        .small()
                        .max_w(px(260.))
                        .tooltip(hint)
                        .on_click(pick)
                        .child(h_flex().min_w_0().gap_1p5().child(dot(color)).child(div().min_w_0().truncate().child(open.name.clone())).children(open.database.clone().map(|d| div().flex_shrink_0().text_color(muted).child(format!("/ {d}")))).child(div().text_xs().text_color(muted).child(open.engine))),
                ),
                Chip::Initials => strip.child(
                    Button::new(("connection", i))
                        .ghost()
                        .small()
                        .accessibility_label(open.name.clone())
                        .tooltip(hint)
                        .on_click(pick)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(22.))
                                .rounded_sm()
                                .border_2()
                                .border_color(color.unwrap_or(muted))
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .child(open_connections::initials(&open.name)),
                        ),
                ),
                Chip::More => {
                    more.push((i, open.name.clone()));
                    strip
                }
            };
        }
        if !more.is_empty() {
            let shell = cx.entity().downgrade();
            strip = strip.child(Button::new("more-connections").ghost().small().label(format!("{} more", more.len())).dropdown_caret(true).dropdown_menu(move |mut menu, _, _| {
                for (i, name) in &more {
                    let (i, shell) = (*i, shell.clone());
                    menu = menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, window, cx| {
                        let _ = shell.update(cx, |this, cx| this.activate(i, window, cx));
                    }));
                }
                menu
            }));
        }
        if picking {
            let back = !self.open.is_empty();
            strip = strip.child(
                h_flex()
                    .id("new-connection-tab")
                    .h(px(30.))
                    .pl_2p5()
                    .when(back, |el| el.pr_1())
                    .when(!back, |el| el.pr_2p5())
                    .gap_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(background)
                    .child(Icon::new(IconName::Plus).xsmall().text_color(muted))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("New connection"))
                    .when(back, |el| {
                        el.child(
                            Button::new("close-new-connection")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .accessibility_label("Close New connection")
                                .tooltip("Back to the open connection")
                                .on_click(cx.listener(|this, _, window, cx| this.activate(this.active, window, cx))),
                        )
                    }),
            );
        }
        strip.child(
            Button::new("open-connection")
                .ghost()
                .small()
                .icon(IconName::Plus)
                .accessibility_label("Open another connection")
                .tooltip("Open another connection")
                .on_click(cx.listener(move |this, _, window, cx| {
                    // Already picking: keep what's typed in the form.
                    if !picking {
                        this.show_connections(window, cx);
                    }
                })),
        )
        .child(div().flex_1())
        .children(waiting.map(|label| {
            Button::new("review-proposals")
                .small()
                .primary()
                .label(label)
                .tooltip("Review pending agent SQL")
                .on_click(|_, window, cx| window.dispatch_action(Box::new(ReviewProposals), cx))
        }))
        .child(crate::theme::picker("theme-strip"))
        .child(settings_button("settings-strip"))
    }
}

/// What to open at start: the connections screen, or (for benchmarks) a query
/// given on the command line.
enum Start {
    Connections,
    Query { title: &'static str, open: Box<dyn FnOnce() -> Task<Result<Session, String>>>, sql: String },
}

fn parse_args(cx: &App) -> Start {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).cloned();
    let num = |i: usize, d: usize| arg(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let usage = || -> ! {
        eprintln!("usage: yadbc [synth ROWS COLS | pg URL SQL | sqlite PATH SQL]");
        std::process::exit(2)
    };
    let executor = cx.background_executor().clone();
    match arg(0).as_deref() {
        None => Start::Connections,
        Some("synth") => {
            let session = Session::Synthetic { rows: num(1, 1_000_000), cols: num(2, 30) };
            Start::Query { title: "synthetic", open: Box::new(move || Task::ready(Ok(session))), sql: "synthetic".into() }
        }
        Some("pg") => {
            let (Some(url), Some(sql)) = (arg(1), arg(2)) else { usage() };
            let open = move || executor.spawn(async move { Pg::connect_url(&url).await.map(Session::Pg) });
            Start::Query { title: "postgres", open: Box::new(open), sql }
        }
        Some("sqlite") => {
            let (Some(path), Some(sql)) = (arg(1), arg(2)) else { usage() };
            Start::Query { title: "sqlite", open: Box::new(move || Task::ready(Ok(Session::Sqlite(yadbc_core::Sqlite::new(path))))), sql }
        }
        Some(_) => usage(),
    }
}

fn main() {
    // `yadbc mcp`: the MCP server over stdio, for AI clients; no window.
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        return yadbc_mcp::serve();
    }
    gpui_kit::application().with_assets(Assets).run(move |cx| {
        gpui_kit::init(cx);
        // A crash leaves its reason in the app log, besides stderr.
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = yadbc_core::log::append(&yadbc_core::log::path("app"), yadbc_core::history::now(), &format!("crashed: {info}"));
            default_hook(info);
        }));
        cx.bind_keys([KeyBinding::new(if cfg!(target_os = "macos") { "cmd-," } else { "ctrl-," }, OpenSettings, None)]);
        let switch = if cfg!(target_os = "macos") {
            ["cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9"]
        } else {
            ["alt-1", "alt-2", "alt-3", "alt-4", "alt-5", "alt-6", "alt-7", "alt-8", "alt-9"]
        };
        cx.bind_keys(switch.into_iter().enumerate().map(|(ix, key)| KeyBinding::new(key, SwitchConnection(ix), None)));
        theme::init(cx);
        vim::init(cx);
        // Ctrl+Enter runs the statement under the cursor; this runs everything.
        cx.bind_keys([KeyBinding::new(
            if cfg!(target_os = "macos") { "cmd-shift-enter" } else { "ctrl-shift-enter" },
            gpui_kit::component::input::Enter { secondary: true, shift: true },
            Some("Input"),
        )]);
        workspace::bind_keys(cx);
        palette::bind_keys(cx);
        cx.bind_keys([KeyBinding::new(
            if cfg!(target_os = "macos") { "cmd-shift-e" } else { "ctrl-shift-e" },
            query_view::ExplainSql,
            Some("Input && mode == editor"),
        )]);
        cx.bind_keys([KeyBinding::new(
            if cfg!(target_os = "macos") { "cmd-shift-f" } else { "ctrl-shift-f" },
            query_view::FormatSql,
            Some("Input && mode == editor"),
        )]);
        // The editor has no default shortcut for suggestions.
        cx.bind_keys([KeyBinding::new("ctrl-space", gpui_kit::component::input::ShowCompletions, Some("Input && mode == editor"))]);
        cx.bind_keys([KeyBinding::new(
            if cfg!(target_os = "macos") { "cmd-c" } else { "ctrl-c" },
            query_view::CopySelection,
            Some("DataTable"),
        )]);
        cx.bind_keys([
            KeyBinding::new("escape", query_view::StopFromGrid, Some("DataTable")),
            KeyBinding::new("shift-up", query_view::ExtendUp, Some("DataTable")),
            KeyBinding::new("shift-down", query_view::ExtendDown, Some("DataTable")),
            KeyBinding::new("shift-left", query_view::ExtendLeft, Some("DataTable")),
            KeyBinding::new("shift-right", query_view::ExtendRight, Some("DataTable")),
            KeyBinding::new("shift-enter", query_view::PreviewCell, Some("DataTable")),
            KeyBinding::new("alt-enter", query_view::FollowReference, Some("DataTable")),
            KeyBinding::new(if cfg!(target_os = "macos") { "cmd-f" } else { "ctrl-f" }, query_view::SearchResults, Some("DataTable")),
        ]);
        let (back, forward) = if cfg!(target_os = "macos") { ("cmd-[", "cmd-]") } else { ("alt-left", "alt-right") };
        cx.bind_keys([
            KeyBinding::new(back, query_view::GoBack, Some("DataTable")),
            KeyBinding::new(forward, query_view::GoForward, Some("DataTable")),
        ]);
        let start = parse_args(cx);
        let base = if cfg!(target_os = "macos") {
            // The connection strip is the title bar, the traffic lights centred in it.
            let mut options = gpui_kit::component::TitleBar::window_options();
            if let Some(titlebar) = &mut options.titlebar {
                titlebar.traffic_light_position = Some(point(px(12.), px((STRIP_HEIGHT - 16.) / 2.)));
            }
            options
        } else {
            WindowOptions::default()
        };
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1400.), px(900.)), cx)),
            // Matches the desktop entry, so Linux docks show the right icon.
            app_id: Some("com.cesarbretana.yadbc".into()),
            ..base
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title("yadbc");
            cx.new(|cx| {
                let history = History::open(&history::default_path())
                    .map_err(|e| report(format!("query history is off: {e}")))
                    .ok()
                    .map(Arc::new);
                // "System" follows the desktop switching between light and dark.
                cx.observe_window_appearance(window, |_, window, cx| {
                    if theme::follows_system(cx) {
                        gpui_kit::component::Theme::sync_system_appearance(Some(window), cx);
                        fonts::apply_ui(cx);
                    }
                })
                .detach();
                let mut shell = Shell {
                    screen: Screen::Message("Connecting…".into()),
                    open: vec![],
                    active: 0,
                    history,
                    _subscription: None,
                    settings: None,
                    focus: cx.focus_handle(),
                    desk: None,
                    proposals: Arc::new([]),
                    seen: None,
                    review: None,
                    tool: None,
                    notice: None,
                    quit_held: false,
                    update: None,
                    dismissed_update: None,
                };
                shell.focus.focus(window, cx);
                // What had focus left the screen, as a button does when Settings
                // covers it: without this, no shortcut would arrive any more.
                cx.on_focus_lost(window, |this: &mut Shell, window, cx| this.focus.focus(window, cx)).detach();
                let weak = cx.entity().downgrade();
                window.on_window_should_close(cx, move |window, cx| weak.update(cx, |this, cx| this.can_quit(window, cx)).unwrap_or(true));
                Shell::watch_inbox(window, cx);
                update_bar::watch(window, cx);
                match start {
                    Start::Connections => shell.show_connections(window, cx),
                    Start::Query { title, open, sql } => {
                        let task = open();
                        cx.spawn_in(window, async move |this, cx| {
                            let result = task.await;
                            let _ = this.update_in(cx, |this, window, cx| match result {
                                // Benchmark runs stay out of the history.
                                Ok(session) => this.add(session, title.into(), Some(sql), None, window, cx),
                                Err(e) => {
                                    this.screen = Screen::Message(format!("Couldn't connect: {e}").into());
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    }
                }
                shell
            })
        })
        .detach_and_log_err(cx);
    });
}
