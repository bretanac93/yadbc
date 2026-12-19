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
use yadbc_core::history::{self, Entry, History};
use yadbc_core::{connections, log};

use crate::history_panel::ago;

/// Entries shown in each log; the history's search box reaches older ones.
const SHOWN: usize = 200;

/// Back to whatever was showing.
pub struct Close;

/// The preferences on the General page: the theme (`None` follows the
/// system) and vim keys.
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub theme: Option<String>,
    pub vim: bool,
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
        let saved = Prefs { theme: crate::theme::chosen(cx), vim: crate::vim::enabled(cx) };
        let mut this = Self {
            focus: cx.focus_handle(),
            history,
            search,
            entries: Ok(vec![]),
            names,
            app_log: vec![],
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
        cx.notify();
    }

    /// `themes`: the names to choose from, besides following the system.
    /// Writes the General page's choices.
    fn save(&mut self, cx: &mut Context<Self>) {
        crate::theme::choose(self.draft.theme.clone(), cx);
        if self.draft.vim != self.saved.vim {
            crate::vim::set(self.draft.vim, cx);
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
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let now = history::now();
        let path = log::path("app");
        let folder = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(path.display().to_string()))
                    .child(Button::new("show-log").small().ghost().label("Show in folder").on_click(move |_, _, cx| cx.reveal_path(&folder))),
            )
            .child(if self.app_log.is_empty() {
                div().text_color(muted).child("Nothing logged.").into_any_element()
            } else {
                v_flex()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .children(self.app_log.iter().map(|(time, text)| {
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
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let themes = ThemeRegistry::global(cx).sorted_themes().iter().map(|t| t.name.clone()).collect();
        let view = cx.entity();
        let settings = Settings::new("settings")
            .searchable(false)
            .sidebar_width(px(200.))
            .page(Self::general(view.clone(), themes))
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
