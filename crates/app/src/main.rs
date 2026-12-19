// Release builds on Windows open no console window next to the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod changes;
mod completions;
mod connection_form;
mod connections_view;
mod fonts;
mod history_panel;
mod query_view;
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
use gpui_kit::*;
use std::sync::Arc;

use history_panel::Recorder;
use workspace::{Back, Workspace};
use yadbc_core::handoff;
use yadbc_core::history::{self, History};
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

/// An error the user should be able to find later: printed, and kept in the
/// app log that Settings shows.
pub fn report(message: impl AsRef<str>) {
    let message = message.as_ref();
    eprintln!("{message}");
    let _ = yadbc_core::log::append(&yadbc_core::log::path("app"), yadbc_core::history::now(), message);
}

/// A button that opens Settings, for the screens' headers.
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

enum Screen {
    Connections(Entity<ConnectionsView>),
    Query(Entity<Workspace>),
    /// Only while a command-line connection is being opened, or if it fails.
    Message(SharedString),
}

/// Holds whichever screen is showing and switches between them.
struct Shell {
    screen: Screen,
    /// `None` if the history file couldn't be opened; queries still run.
    history: Option<Arc<History>>,
    _subscription: Option<Subscription>,
    _reopen: Option<Subscription>,
    /// Shown over the screen, which keeps running beneath.
    settings: Option<(Entity<SettingsView>, Subscription)>,
    /// Holds focus when nothing in a screen does, so app-wide keys like Ctrl+, still arrive.
    focus: FocusHandle,
    /// Where SQL an agent sent went, when it couldn't go to an open tab.
    notice: Option<SharedString>,
    /// A newer release, from the check update_bar runs.
    update: Option<update_bar::Update>,
    /// The version Later dismissed, not offered again until the app restarts.
    dismissed_update: Option<String>,
}

impl Shell {
    /// Checks every second for SQL agents sent through the MCP server.
    fn watch_inbox(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let sent = cx.background_executor().spawn(async { handoff::take(&handoff::inbox()) }).await;
                let alive = this.update_in(cx, |this, window, cx| {
                    for (connection, text) in sent {
                        this.received(connection, text, window, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// SQL from an agent: after the open tab's when its connection is open, else
    /// at the end of that connection's latest script, which opens on connecting.
    fn received(&mut self, connection: String, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Screen::Query(workspace) = &self.screen
            && workspace.read(cx).is_connection(&connection)
        {
            workspace.update(cx, |w, cx| w.append_sql(text, window, cx));
            window.activate_window();
            return;
        }
        let saved = yadbc_core::connections::load(&yadbc_core::connections::default_path()).unwrap_or_default();
        let name = saved.iter().find(|c| c.id == connection).map_or("a connection".to_string(), |c| format!("“{}”", c.name));
        let notice = match handoff::append_to_latest(&yadbc_core::scripts::dir(&connection), &text) {
            Ok(path) => format!("Agent SQL added to “{}” for {name}. Connect to review.", yadbc_core::scripts::name(&path)),
            Err(e) => {
                report(format!("couldn't keep SQL an agent sent: {e}"));
                format!("Couldn’t save agent SQL for {name}: {e}")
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
            this.show_query(ev.session.clone(), ev.connection.name.clone().into(), None, Some(ev.connection.clone()), window, cx);
        }));
        self.screen = Screen::Connections(view);
        cx.notify();
    }

    fn show_query(
        &mut self,
        session: Session,
        name: SharedString,
        sql: Option<String>,
        saved: Option<yadbc_core::connections::Connection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // History and scripts belong to a saved connection.
        let recorder = saved.as_ref().zip(self.history.clone()).map(|(c, history)| Recorder { history, connection: c.id.clone() });
        let (name_for_reopen, saved_for_reopen) = (name.clone(), saved.clone());
        let view = cx.new(|cx| Workspace::new(session, name, sql, saved, recorder, window, cx));
        self._subscription = Some(cx.subscribe_in(&view, window, |this, _, _: &Back, window, cx| {
            this.show_connections(window, cx);
        }));
        // Another database on the same server: the same connection, opened again.
        let (name, saved) = (name_for_reopen, saved_for_reopen);
        self._reopen = Some(cx.subscribe_in(&view, window, move |this, _, ev: &workspace::Reopen, window, cx| {
            this.show_query(ev.0.clone(), name.clone(), None, saved.clone(), window, cx);
        }));
        self.screen = Screen::Query(view);
        cx.notify();
    }
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match (&self.settings, &self.screen) {
            (Some((view, _)), _) => view.clone().into_any_element(),
            (None, Screen::Connections(view)) => view.clone().into_any_element(),
            (None, Screen::Query(view)) => view.clone().into_any_element(),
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
            .children(self.update.as_ref().map(|u| update_bar::render(u, cx)))
            .children(notice)
            .child(div().flex_1().min_h_0().child(body))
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
            KeyBinding::new("shift-up", query_view::ExtendUp, Some("DataTable")),
            KeyBinding::new("shift-down", query_view::ExtendDown, Some("DataTable")),
            KeyBinding::new("shift-left", query_view::ExtendLeft, Some("DataTable")),
            KeyBinding::new("shift-right", query_view::ExtendRight, Some("DataTable")),
            KeyBinding::new("shift-enter", query_view::PreviewCell, Some("DataTable")),
        ]);
        let start = parse_args(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1400.), px(900.)), cx)),
            // Matches the desktop entry, so Linux docks show the right icon.
            app_id: Some("com.cesarbretana.yadbc".into()),
            ..Default::default()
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
                    history,
                    _subscription: None,
                    _reopen: None,
                    settings: None,
                    focus: cx.focus_handle(),
                    notice: None,
                    update: None,
                    dismissed_update: None,
                };
                shell.focus.focus(window, cx);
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
                                Ok(session) => this.show_query(session, title.into(), Some(sql), None, window, cx),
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
