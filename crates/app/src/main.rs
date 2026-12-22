// Release builds on Windows open no console window next to the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod changes;
mod completions;
mod connection_form;
mod connection_list;
mod connection_url;
mod connections_view;
mod fonts;
mod history_panel;
mod open_connections;
mod palette;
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
use workspace::{Back, Workspace};
use yadbc_core::access::{self, Access};
use yadbc_core::connections::Connection;
use yadbc_core::handoff::{self, Delivery};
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
            "icons/link.svg" => Some(include_bytes!("../assets/icons/link.svg")),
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

actions!(yadbc, [OpenSettings]);
// ⌘1…9 (Alt+1…9 elsewhere): switch to that open connection.
actions!(yadbc, [Connection1, Connection2, Connection3, Connection4, Connection5, Connection6, Connection7, Connection8, Connection9]);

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
    _subscriptions: [Subscription; 2],
}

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
    /// Where SQL an agent sent went, when it couldn't go to an open tab.
    notice: Option<SharedString>,
    /// Quitting stopped for an open transaction.
    quit_held: bool,
    /// Connections (by id) with agent SQL waiting for a reconnect, and the
    /// notice shown for each: once, though the SQL is checked every second.
    waiting: Vec<(String, SharedString)>,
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
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let Ok(open) = this.update(cx, |this, _| this.open_saved()) else { break };
                let sent = cx
                    .background_executor()
                    .spawn(async move {
                        let inbox = handoff::inbox();
                        let saved = || access::saved(&connections::default_path(), &settings::default_path());
                        // Failing that, the server sees nothing open and asks
                        // for a connection by name: nothing is lost.
                        if let Err(e) = handoff::publish_open(&inbox, &published(open, &saved())) {
                            eprintln!("couldn't list the open connections for agents: {e}");
                        }
                        let notes = handoff::pending(&inbox);
                        // Read after the notes, so it's never older than one.
                        (!notes.is_empty()).then(|| (notes, saved()))
                    })
                    .await;
                let alive = this.update_in(cx, |this, window, cx| {
                    if let Some((notes, saved)) = sent {
                        this.receive(notes, &saved, window, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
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

    /// Delivers, discards or keeps each note agents sent.
    fn receive(
        &mut self,
        notes: Vec<(std::path::PathBuf, handoff::Note)>,
        saved: &Result<Vec<(Connection, Access)>, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = published(self.open_saved(), saved);
        for (path, note) in notes {
            let opened = self.open.iter().filter_map(|o| o.saved.as_ref()).find(|c| c.id == note.connection);
            let decision = handoff::delivery(&note.connection, saved, opened);
            if let Delivery::Keep(waiting) = decision {
                if let Some(conn) = waiting && !self.waiting.iter().any(|(id, _)| *id == conn.id) {
                    let notice = SharedString::from(format!("Agent SQL for “{}” is waiting: reconnect, its settings changed.", conn.name));
                    self.waiting.push((conn.id.clone(), notice.clone()));
                    self.notice = Some(notice);
                    cx.notify();
                }
                continue;
            }
            // No longer waiting for a reconnect.
            if let Some(ix) = self.waiting.iter().position(|(id, _)| *id == note.connection) {
                let (_, notice) = self.waiting.remove(ix);
                self.notice.take_if(|shown| *shown == notice);
                cx.notify();
            }
            match decision {
                Delivery::Deliver(conn) => {
                    if handoff::claim(&path, &note, &open) {
                        self.received(conn, note.text, window, cx);
                    }
                }
                Delivery::Discard(conn) => {
                    if std::fs::remove_file(&path).is_ok() {
                        self.notice = Some(match conn {
                            Some(c) => format!("Agent SQL for “{}” was discarded: agents are disabled there.", c.name).into(),
                            None => "Agent SQL was discarded: its connection was deleted.".into(),
                        });
                        cx.notify();
                    }
                }
                Delivery::Keep(_) => {}
            }
        }
    }

    /// SQL from an agent for `conn`: after the active tab's when it's open, else
    /// at the end of its latest script, which opens on connecting.
    fn received(&mut self, conn: &Connection, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.open.iter().position(|o| o.saved.as_ref().is_some_and(|c| c.id == conn.id)) {
            self.activate(ix, window, cx);
            self.open[ix].workspace.update(cx, |w, cx| w.append_sql(text, window, cx));
            window.activate_window();
            return;
        }
        let name = &conn.name;
        let notice = match handoff::append_to_latest(&yadbc_core::scripts::dir(&conn.id), &text) {
            Ok(path) => format!("Agent SQL added to “{}” for “{name}”. Connect to review.", yadbc_core::scripts::name(&path)),
            Err(e) => {
                report(format!("couldn't keep SQL an agent sent: {e}"));
                format!("Couldn’t save agent SQL for “{name}”: {e}")
            }
        };
        self.notice = Some(notice.into());
        cx.notify();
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
                    self.notice = Some("Still using the previous connection. Finish the edits or transaction in this tab, then reconnect.".into());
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
        Open { workspace, name, color, engine, initial_database, database: None, saved, _subscriptions: [close, reopen] }
    }

    /// Whether quitting loses no transaction or save; else shows the first tab with one.
    fn can_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let held = self.open.iter().position(|o| o.workspace.update(cx, |w, cx| w.show_unfinished(window, cx)));
        self.quit_held = held.is_some();
        if let Some(ix) = held {
            self.settings = None;
            self.activate(ix, window, cx);
        }
        held.is_none()
    }

    fn index_of(&self, workspace: &Entity<Workspace>) -> Option<usize> {
        self.open.iter().position(|o| o.workspace == *workspace)
    }

    /// Shows the open connection at `ix`.
    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.open.get(ix) else { return };
        self.active = ix;
        self.screen = Screen::Query;
        self._subscription = None;
        open.workspace.update(cx, |w, cx| w.focus(window, cx));
        cx.notify();
    }

    /// Closes the open connection at `ix`, dropping its tabs and their
    /// connections. The workspace has already checked for unsaved edits.
    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.open.len() {
            return;
        }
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
        let body = match (&self.settings, &self.screen) {
            (Some((view, _)), _) => view.clone().into_any_element(),
            (None, Screen::Connections(view)) => view.clone().into_any_element(),
            (None, Screen::Query) => match self.open.get(self.active) {
                Some(open) => open.workspace.clone().into_any_element(),
                None => div().into_any_element(),
            },
            (None, Screen::Message(text)) => div().p_6().child(text.clone()).into_any_element(),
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
            .map(|el| on_connection_keys(el, cx))
    }
}

/// The key that switches to the `n`th open connection, as tooltips show it.
fn connection_key(n: usize) -> String {
    if cfg!(target_os = "macos") { format!("⌘{n}") } else { format!("Alt+{n}") }
}

fn on_connection_keys(el: Div, cx: &mut Context<Shell>) -> Div {
    el.on_action(cx.listener(|this, _: &Connection1, window, cx| this.activate(0, window, cx)))
        .on_action(cx.listener(|this, _: &Connection2, window, cx| this.activate(1, window, cx)))
        .on_action(cx.listener(|this, _: &Connection3, window, cx| this.activate(2, window, cx)))
        .on_action(cx.listener(|this, _: &Connection4, window, cx| this.activate(3, window, cx)))
        .on_action(cx.listener(|this, _: &Connection5, window, cx| this.activate(4, window, cx)))
        .on_action(cx.listener(|this, _: &Connection6, window, cx| this.activate(5, window, cx)))
        .on_action(cx.listener(|this, _: &Connection7, window, cx| this.activate(6, window, cx)))
        .on_action(cx.listener(|this, _: &Connection8, window, cx| this.activate(7, window, cx)))
        .on_action(cx.listener(|this, _: &Connection9, window, cx| this.activate(8, window, cx)))
}

impl Shell {
    fn render_quit_held(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        use gpui_kit::component::{Sizable as _, h_flex};
        if !self.quit_held || !self.open.iter().any(|o| o.workspace.read(cx).has_transaction(cx)) {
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
                .child(div().flex_1().child("yadbc is still open because a transaction is, or may be. Quitting rolls back every open transaction."))
                .child(Button::new("stay").ghost().small().label("Stay").on_click(cx.listener(|this, _, _, cx| {
                    this.quit_held = false;
                    cx.notify();
                })))
                .child(Button::new("quit-anyway").danger().small().label("Roll back and quit").on_click(|_, _, cx| cx.quit())),
        )
    }

    /// One chip per open connection, then + to open another. Chips that don't
    /// fit shrink to initials, then go to a "more" menu (see `open_connections::fit`).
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
        // Less the + button, the theme and settings buttons, that tab, and on
        // macOS the traffic lights.
        let lights = if cfg!(target_os = "macos") { 80.0 } else { 0.0 };
        let room = f32::from(window.viewport_size().width) - 16.0 - 30.0 - sizes.gap - 68.0 - lights - if picking { 180.0 } else { 0.0 };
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
        cx.bind_keys([
            KeyBinding::new(switch[0], Connection1, None),
            KeyBinding::new(switch[1], Connection2, None),
            KeyBinding::new(switch[2], Connection3, None),
            KeyBinding::new(switch[3], Connection4, None),
            KeyBinding::new(switch[4], Connection5, None),
            KeyBinding::new(switch[5], Connection6, None),
            KeyBinding::new(switch[6], Connection7, None),
            KeyBinding::new(switch[7], Connection8, None),
            KeyBinding::new(switch[8], Connection9, None),
        ]);
        theme::init(cx);
        vim::init(cx);
        // Ctrl+Enter runs the statement under the cursor; this runs everything.
        cx.bind_keys([KeyBinding::new(
            if cfg!(target_os = "macos") { "cmd-shift-enter" } else { "ctrl-shift-enter" },
            gpui_kit::component::input::Enter { secondary: true, shift: true },
            Some("Input"),
        )]);
        // The editor has no default shortcut for suggestions.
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
                    notice: None,
                    quit_held: false,
                    waiting: vec![],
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
