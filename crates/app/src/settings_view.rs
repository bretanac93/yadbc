//! Settings: preferences, and the logs to read back.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::setting::{SettingField, SettingGroup, SettingItem, SettingPage, Settings};
use gpui_kit::component::theme::ThemeRegistry;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::clients::{Client, Places, Status};
use yadbc_core::history::{self, Entry, History};
use yadbc_core::settings::{self, Guard};
use yadbc_core::{connections, handoff, log};

use crate::history_panel::ago;

/// Entries shown in each log; the history's search box reaches older ones.
const SHOWN: usize = 200;

/// Back to whatever was showing.
pub struct Close;

/// The preferences that wait for Save: the theme (`None` follows the
/// system), vim keys, and what AI agents may run.
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub theme: Option<String>,
    pub vim: bool,
    pub agents: Guard,
}

/// A few rows for the theme preview's table.
const SAMPLE: [[&str; 4]; 4] = [
    ["1", "Ada Lovelace", "shipped", "129.00"],
    ["2", "Alan Turing", "pending", "349.99"],
    ["3", "Grace Hopper", "delivered", "NULL"],
    ["4", "Linus Torvalds", "shipped", "29.97"],
];

struct SampleTable;

impl TableDelegate for SampleTable {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, _: &App) -> usize {
        SAMPLE.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        let name = ["id", "customer", "status", "total"][ix];
        Column::new(name, name).width(px([60., 160., 110., 90.][ix]))
    }

    fn render_td(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let value = SAMPLE[row][col];
        div().when(value == "NULL", |d| d.text_color(cx.theme().muted_foreground)).child(value)
    }
}

pub struct SettingsView {
    focus: FocusHandle,
    /// `None` if the history file couldn't be opened.
    history: Option<Arc<History>>,
    search: Entity<InputState>,
    /// Every connection's runs, newest first: (connection id, entry).
    entries: Result<Vec<(String, Entry)>, String>,
    /// Saved connections' names by id; a deleted connection shows its id.
    names: HashMap<String, String>,
    app_log: Vec<(u64, String)>,
    /// What agents did through the MCP server.
    mcp_log: Vec<(u64, String)>,
    /// What clients start as the MCP server (with `mcp`); `None` if it can't be found.
    program: Option<std::path::PathBuf>,
    clients: Vec<(Client, Status)>,
    /// The last install or removal that failed, and why.
    client_error: Option<(Client, String)>,
    _installing: Option<Task<()>>,
    /// What's saved, and what the General page shows. The theme is applied
    /// as it's picked; nothing is written until Save.
    saved: Prefs,
    draft: Prefs,
    sample_sql: Entity<EditorState>,
    sample_table: Entity<TableState<SampleTable>>,
    _subscription: Subscription,
}

impl EventEmitter<Close> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SettingsView {
    pub fn new(history: Option<Arc<History>>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search the SQL"));
        let _subscription = cx.subscribe(&search, |this, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                this.reload(cx);
            }
        });
        let names = connections::load(&connections::default_path())
            .unwrap_or_default()
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        let sample_sql = cx.new(|cx| {
            let mut e = EditorState::new(window, cx).language("sql").line_number(true);
            e.set_value("-- Orders shipped this week\nselect id, customer, total\nfrom orders\nwhere status = 'shipped' and total > 100;", window, cx);
            e
        });
        let sample_table = cx.new(|cx| TableState::new(SampleTable, window, cx));
        let agents = settings::load(&settings::default_path()).agents;
        let saved = Prefs { theme: crate::theme::chosen(cx), vim: crate::vim::enabled(cx), agents };
        let mut this = Self {
            focus: cx.focus_handle(),
            history,
            search,
            entries: Ok(vec![]),
            names,
            app_log: vec![],
            mcp_log: vec![],
            program: handoff::app_program(),
            clients: vec![],
            client_error: None,
            _installing: None,
            draft: saved.clone(),
            saved,
            sample_sql,
            sample_table,
            _subscription,
        };
        this.reload(cx);
        this
    }

    /// Reads the logs again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let filter = self.search.read(cx).value().to_string();
        self.entries = match &self.history {
            Some(h) => h.search_all(filter.trim(), SHOWN).map_err(|e| e.to_string()),
            None => Err("The history file couldn't be opened.".into()),
        };
        self.app_log = log::tail(&log::path("app"), SHOWN);
        self.mcp_log = log::tail(&log::path("mcp"), SHOWN);
        let at = Places::here();
        let program = self.program.clone().unwrap_or_default();
        self.clients = Client::ALL.iter().map(|&c| (c, c.status(&at, &program))).collect();
        cx.notify();
    }

    /// Adds the server to `client`'s config, or takes it out, off the UI
    /// thread: Claude Code's goes through its own command.
    fn set_installed(&mut self, client: Client, install: bool, cx: &mut Context<Self>) {
        let Some(program) = self.program.clone() else { return };
        self.client_error = None;
        let work = cx.background_executor().spawn(async move {
            let at = Places::here();
            if install { client.install(&at, &program) } else { client.remove(&at) }
        });
        self._installing = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Err(e) = result {
                    this.client_error = Some((client, e));
                }
                this.reload(cx);
            });
        }));
    }

    /// `themes`: the names to choose from, besides following the system.
    /// Writes the General page's choices.
    fn save(&mut self, cx: &mut Context<Self>) {
        crate::theme::choose(self.draft.theme.clone(), cx);
        if self.draft.vim != self.saved.vim {
            crate::vim::set(self.draft.vim, cx);
        }
        if self.draft.agents != self.saved.agents {
            let path = settings::default_path();
            if let Err(e) = settings::save(&path, &settings::Settings { agents: self.draft.agents, ..settings::load(&path) }) {
                crate::report(format!("couldn't save the agents setting: {e}"));
            }
        }
        self.saved = self.draft.clone();
        cx.notify();
    }

    /// Drops unsaved choices, putting the saved theme back.
    fn discard(&mut self, cx: &mut Context<Self>) {
        if self.draft.theme != self.saved.theme {
            crate::theme::preview(self.saved.theme.clone(), cx);
        }
        self.draft = self.saved.clone();
        cx.notify();
    }

    /// Leaves Settings; a theme picked but not saved is put back.
    fn close(&mut self, cx: &mut Context<Self>) {
        if self.draft.theme != self.saved.theme {
            crate::theme::preview(self.saved.theme.clone(), cx);
        }
        cx.emit(Close);
    }

    /// `themes`: the names to choose from, besides following the system.
    fn general(view: Entity<Self>, themes: Vec<SharedString>) -> SettingPage {
        let theme = SettingField::scrollable_dropdown(
            std::iter::once(("".into(), "System light or dark".into()))
                .chain(themes.into_iter().map(|n| (n.clone(), n)))
                .collect(),
            {
                let view = view.clone();
                move |cx| view.read(cx).draft.theme.clone().unwrap_or_default().into()
            },
            {
                let view = view.clone();
                move |name, cx| {
                    let name = (!name.is_empty()).then(|| name.to_string());
                    crate::theme::preview(name.clone(), cx);
                    view.update(cx, |v, cx| {
                        v.draft.theme = name;
                        cx.notify();
                    });
                }
            },
        );
        let vim = SettingField::switch(
            {
                let view = view.clone();
                move |cx| view.read(cx).draft.vim
            },
            {
                let view = view.clone();
                move |on, cx| view.update(cx, |v, cx| {
                    v.draft.vim = on;
                    cx.notify();
                })
            },
        );
        let preview = {
            let view = view.clone();
            SettingItem::render(move |_, _, cx| view.read(cx).render_preview(cx))
        };
        SettingPage::new("General")
            .group(
                SettingGroup::new()
                    .title("Appearance")
                    .item(SettingItem::new("Theme", theme).description("System follows the desktop's light or dark mode."))
                    .item(preview),
            )
            .group(SettingGroup::new().title("Editor").item(SettingItem::new("Vim keys", vim).description("Normal, insert and visual modes in the SQL editor.")))
    }

    /// A sample editor and table, drawn in the theme being picked.
    fn render_preview(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .w_full()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .overflow_hidden()
            .child(div().h(px(110.)).child(Editor::new(&self.sample_sql).bordered(false).readonly(true).aria_label("Theme preview SQL").size_full()))
            .child(
                div()
                    .h(px(150.))
                    .border_t_1()
                    .border_color(theme.border)
                    .font_family(theme.mono_font_family.clone())
                    .child(DataTable::new(&self.sample_table).xsmall().bordered(false)),
            )
            .into_any_element()
    }

    fn agents_page(view: Entity<Self>) -> SettingPage {
        let mode = SettingField::scrollable_dropdown(
            [(Guard::Strict, "Strict"), (Guard::Reads, "Default"), (Guard::Off, "Off")]
                .into_iter()
                .map(|(g, label)| (guard_key(g).into(), label.into()))
                .collect(),
            {
                let view = view.clone();
                move |cx| guard_key(view.read(cx).draft.agents).into()
            },
            {
                let view = view.clone();
                move |key, cx| {
                    view.update(cx, |v, cx| {
                        v.draft.agents = guard_from_key(&key);
                        cx.notify();
                    })
                }
            },
        );
        let explain = {
            let view = view.clone();
            SettingItem::render(move |_, _, cx| view.read(cx).render_guard(cx))
        };
        let clients = {
            let view = view.clone();
            SettingItem::render(move |_, _, cx| render_clients(&view, cx))
        };
        SettingPage::new("AI agents")
            .description("AI assistants reach your saved connections through yadbc's MCP server. Passwords stay in the keyring.")
            .group(SettingGroup::new().title("What agents may run").item(SettingItem::new("Mode", mode)).item(explain))
            .group(SettingGroup::new().title("Clients").item(clients))
            .group(SettingGroup::new().title("Activity").item(SettingItem::render(move |_, _, cx| {
                let v = view.read(cx);
                render_log(&log::path("mcp"), &v.mcp_log, "No agent has used yadbc yet.", cx)
            })))
    }

    fn render_guard(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let text = match self.draft.agents {
            Guard::Strict => "Agents run nothing. Every query they write is added to your scratchpad, for you to read and run.",
            Guard::Reads => {
                "Agents run queries that read, in a read-only transaction that's rolled back. SQL that changes data or schema is added to your scratchpad, for you to read and run."
            }
            Guard::Off => "Agents run anything, writes and schema changes included, and they take effect at once.",
        };
        v_flex()
            .w_full()
            .gap_1()
            .text_sm()
            .child(div().text_color(theme.muted_foreground).child(text))
            .when(self.draft.agents == Guard::Off, |d| {
                d.child(
                    div()
                        .p_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.danger)
                        .text_color(theme.danger)
                        .child("An agent can delete or change data by mistake. Use this only with local, disposable databases. Connections marked read-only still refuse writes."),
                )
            })
            .into_any_element()
    }

    fn history_page(view: Entity<Self>) -> SettingPage {
        SettingPage::new("Query history")
            .description("Statements run from the editor, on every connection. Click one to copy it.")
            .group(SettingGroup::new().item(SettingItem::render(move |_, _, cx| view.read(cx).render_history(cx))))
    }

    fn app_log_page(view: Entity<Self>) -> SettingPage {
        SettingPage::new("App log")
            .description("Errors the app hit, such as a setting it couldn't save.")
            .group(SettingGroup::new().item(SettingItem::render(move |_, _, cx| view.read(cx).render_app_log(cx))))
    }

    fn render_history(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger, hover) = (theme.muted_foreground, theme.danger, theme.list_hover);
        let mono = theme.mono_font_family.clone();
        let now = history::now();
        let list = match &self.entries {
            Err(e) => div().text_color(danger).child(format!("Couldn't read the history: {e}")).into_any_element(),
            Ok(entries) if entries.is_empty() => div().text_color(muted).child("Nothing yet.").into_any_element(),
            Ok(entries) => v_flex()
                .children(entries.iter().enumerate().map(|(i, (conn, e))| {
                    let first: String = e.sql.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(160).collect();
                    let outcome = match (&e.error, e.rows) {
                        (Some(err), _) => err.lines().next().unwrap_or("").to_string(),
                        (None, Some(rows)) => format!("{rows} {}", if rows == 1 { "row" } else { "rows" }),
                        (None, None) => "Canceled".into(),
                    };
                    let name = self.names.get(conn).map_or(conn.as_str(), String::as_str);
                    let meta = format!("{name} · {} · {} ms · {outcome}", ago(now.saturating_sub(e.ran_at)), e.elapsed.as_millis());
                    let sql = e.sql.clone();
                    v_flex()
                        .id(("settings-history", i))
                        .px_2()
                        .py_1p5()
                        .gap_0p5()
                        .rounded(cx.theme().radius)
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .tooltip({
                            let sql = SharedString::from(sql.chars().take(2000).collect::<String>());
                            move |window, cx| Tooltip::new(sql.clone()).build(window, cx)
                        })
                        .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(sql.clone())))
                        .child(div().font_family(mono.clone()).text_sm().truncate().child(first))
                        .child(div().text_xs().truncate().text_color(if e.error.is_some() { danger } else { muted }).child(meta))
                }))
                .into_any_element(),
        };
        v_flex()
            .w_full()
            .gap_2()
            .child(Input::new(&self.search).small().cleanable(true).aria_label("Search history"))
            .child(list)
            .into_any_element()
    }

    fn render_app_log(&self, cx: &App) -> AnyElement {
        render_log(&log::path("app"), &self.app_log, "Nothing logged.", cx)
    }
}

fn guard_key(guard: Guard) -> &'static str {
    match guard {
        Guard::Strict => "strict",
        Guard::Reads => "default",
        Guard::Off => "off",
    }
}

fn guard_from_key(key: &str) -> Guard {
    match key {
        "strict" => Guard::Strict,
        "off" => Guard::Off,
        _ => Guard::Reads,
    }
}

/// A log's entries, newest first, with where the file is.
fn render_log(path: &std::path::Path, entries: &[(u64, String)], empty: &'static str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let now = history::now();
    let folder = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let name = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    v_flex()
        .w_full()
        .gap_2()
        .child(
            h_flex()
                .gap_2()
                .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(path.display().to_string()))
                .child(Button::new(SharedString::from(format!("show-{name}-log"))).small().ghost().label("Show in folder").on_click(move |_, _, cx| cx.reveal_path(&folder))),
        )
        .child(if entries.is_empty() {
            div().text_color(muted).child(empty).into_any_element()
        } else {
            v_flex()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .children(entries.iter().map(|(time, text)| {
                    h_flex()
                        .gap_3()
                        .py_0p5()
                        .items_start()
                        .child(div().flex_shrink_0().w(px(80.)).text_color(muted).child(ago(now.saturating_sub(*time))))
                        .child(div().flex_1().min_w_0().child(text.clone()))
                }))
                .into_any_element()
        })
        .into_any_element()
}

/// When `client` last called a tool, from the activity log (newest first).
fn last_used(client: Client, log: &[(u64, String)]) -> Option<u64> {
    let prefix = format!("{} · ", client.label());
    log.iter().find(|(_, text)| text.starts_with(&prefix)).map(|(time, _)| *time)
}

/// Each client: whether yadbc is set up in it, and the button to change that.
fn render_clients(view: &Entity<SettingsView>, cx: &App) -> AnyElement {
    let v = view.read(cx);
    let theme = cx.theme();
    let (muted, danger) = (theme.muted_foreground, theme.danger);
    let Some(program) = v.program.clone() else {
        return div().text_color(danger).child("Couldn't find the yadbc program to point clients at.").into_any_element();
    };
    let now = history::now();
    v_flex()
        .w_full()
        .gap_1()
        .children(v.clients.iter().map(|&(client, ref status)| {
            let (state, action) = match status {
                Status::Absent => ("Not found on this computer".to_string(), None),
                Status::NotInstalled => ("Not set up".to_string(), Some(("Install", true))),
                Status::Installed => ("Set up".to_string(), Some(("Remove", false))),
                Status::Elsewhere(other) => (format!("Points at {other}"), Some(("Update", true))),
            };
            let used = last_used(client, &v.mcp_log).map(|t| format!(" · used {}", ago(now.saturating_sub(t)))).unwrap_or_default();
            let error = v.client_error.as_ref().filter(|(c, _)| *c == client).map(|(_, e)| e.clone());
            let id = client.label().to_lowercase().replace(' ', "-");
            let by_hand = client.by_hand(&program);
            v_flex()
                .py_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().w(px(130.)).flex_shrink_0().font_weight(FontWeight::MEDIUM).child(client.label()))
                        .child(div().flex_1().min_w_0().truncate().text_sm().text_color(muted).child(format!("{state}{used}")))
                        .child(
                            Button::new(SharedString::from(format!("copy-{id}")))
                                .small()
                                .ghost()
                                .label("Copy setup")
                                .accessibility_label(format!("Copy setup for {}", client.label()))
                                .tooltip("Copy the command or config to add it by hand")
                                .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(by_hand.clone()))),
                        )
                        .when_some(action, |row, (label, install)| {
                            let view = view.clone();
                            row.child(
                                Button::new(SharedString::from(format!("{}-{id}", label.to_lowercase())))
                                    .small()
                                    .when(install, |b| b.primary())
                                    .when(!install, |b| b.ghost())
                                    .label(label)
                                    .accessibility_label(format!("{label} for {}", client.label()))
                                    .on_click(move |_, _, cx| view.update(cx, |v, cx| v.set_installed(client, install, cx))),
                            )
                        }),
                )
                .when_some(error, |d, e| d.child(div().text_xs().text_color(danger).child(e)))
        }))
        .child(div().pt_1().text_xs().text_color(muted).child(format!("Clients start “{} mcp”. Restart a client after installing.", program.display())))
        .into_any_element()
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let themes = ThemeRegistry::global(cx).sorted_themes().iter().map(|t| t.name.clone()).collect();
        let view = cx.entity();
        let settings = Settings::new("settings")
            .searchable(false)
            .sidebar_width(px(200.))
            .page(Self::general(view.clone(), themes))
            .page(Self::agents_page(view.clone()))
            .page(Self::history_page(view.clone()))
            .page(Self::app_log_page(view));
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("SettingsView")
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" {
                    this.close(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                h_flex()
                    .gap_1()
                    .px_2()
                    .h(px(36.))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("close-settings")
                            .ghost()
                            .small()
                            .icon(IconName::ArrowLeft)
                            .accessibility_label("Close settings")
                            .tooltip("Back (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    )
                    .child(div().flex_1().font_weight(FontWeight::MEDIUM).child("Settings"))
                    // Only while there's something to save.
                    .when(self.draft != self.saved, |bar| {
                        bar.child(div().text_xs().text_color(cx.theme().muted_foreground).mr_1().child("Unsaved changes"))
                            .child(Button::new("discard-settings").small().ghost().label("Discard").on_click(cx.listener(|this, _, _, cx| this.discard(cx))))
                            .child(Button::new("save-settings").small().primary().label("Save").on_click(cx.listener(|this, _, _, cx| this.save(cx))))
                    }),
            )
            .child(div().flex_1().min_h_0().child(settings))
    }
}
