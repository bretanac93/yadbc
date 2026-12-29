//! Settings: preferences, and the logs to read back.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::input::{EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::setting::{SettingField, SettingGroup, SettingItem, SettingPage, Settings};
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::component::theme::ThemeRegistry;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::access::Access;
use yadbc_core::clients::{Client, Places, Status};
use yadbc_core::history::{self, Entry, History};
use yadbc_core::settings::{self, FontChoice, Fonts, Guard, Settings as Prefs, TextRendering};
use yadbc_core::activity::{self, Filter, Line, Outcome, REVIEW};
use yadbc_core::{connections, handoff, log};

use crate::history_panel::ago;
use crate::shortcuts;

/// Entries shown in each log; the history's search box reaches older ones.
const SHOWN: usize = 200;

/// Back to whatever was showing.
pub struct Close;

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

    fn column(&self, ix: usize, cx: &App) -> Column {
        let name = ["id", "customer", "status", "total"][ix];
        Column::new(name, name).width(px([60., 160., 110., 90.][ix] * crate::fonts::table_size(cx) / 12.))
    }

    fn render_td(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let value = SAMPLE[row][col];
        div().when(value == "NULL", |d| d.text_color(cx.theme().muted_foreground)).child(value)
    }
}

/// The next key pressed becomes a command's shortcut.
struct Recording {
    /// Which of [`shortcuts::commands`].
    command: usize,
    /// The last key pressed only types text.
    refused: bool,
    _no_shortcuts: Subscription,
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
    mcp_log: Vec<(u64, Line)>,
    /// Which of it shows.
    filter: Filter,
    activity_scroll: ScrollHandle,
    _activity_watch: Task<()>,
    /// What clients start as the MCP server (with `mcp`); `None` if it can't be found.
    program: Option<std::path::PathBuf>,
    clients: Vec<(Client, Status)>,
    /// The last install or removal that failed, and why.
    client_error: Option<(Client, String)>,
    installing: Option<(Client, Task<()>)>,
    save_failed: bool,
    /// Appearance previews before Save. Client setup is independent.
    saved: Prefs,
    draft: Prefs,
    shortcut_search: Entity<InputState>,
    recording: Option<Recording>,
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
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        let _subscription = cx.subscribe(&search, |this, _, ev, cx| {
            if matches!(ev, InputEvent::Change) {
                this.reload(cx);
            }
        });
        let names = connections::load(&connections::default_path())
            .unwrap_or_default()
            .connections
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        let sample_sql = cx.new(|cx| {
            let mut e = EditorState::new(window, cx).language("sql").line_number(true);
            e.set_value("select *\nfrom orders\norder by id\nlimit 4;", window, cx);
            e
        });
        let sample_table = cx.new(|cx| TableState::new(SampleTable, window, cx));
        let file = settings::load(&settings::default_path());
        let saved = Prefs {
            theme: crate::theme::chosen(cx),
            vim: crate::vim::enabled(cx),
            fonts: crate::fonts::current(cx).clone(),
            agents: file.agents,
            check_updates: file.check_updates,
            shortcuts: file.shortcuts,
        };
        let mut this = Self {
            focus: cx.focus_handle(),
            history,
            search,
            entries: Ok(vec![]),
            names,
            app_log: vec![],
            mcp_log: vec![],
            filter: Filter::default(),
            activity_scroll: ScrollHandle::new(),
            _activity_watch: Self::watch_activity(cx),
            program: handoff::app_program(),
            clients: vec![],
            client_error: None,
            installing: None,
            save_failed: false,
            draft: saved.clone(),
            saved,
            shortcut_search: cx.new(|cx| InputState::new(window, cx).placeholder("Search shortcuts")),
            recording: None,
            sample_sql,
            sample_table,
            _subscription,
        };
        this.reload(cx);
        this
    }

    // The MCP server writes from another process. Only read the log when it changes.
    fn watch_activity(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let path = log::path("mcp");
            let mut last = None;
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                // Freeze the bounded tail while reading older lines, even as the file rolls over.
                if !this.read_with(cx, |v, _| v.following_activity()).unwrap_or(false) {
                    continue;
                }
                let path = path.clone();
                let (stamp, entries) = cx.background_executor().spawn(async move {
                    let stamp = path.metadata().ok().map(|m| (m.len(), m.modified().ok()));
                    (stamp, (stamp != last).then(|| activity::read(&path)))
                }).await;
                let Some(entries) = entries else { continue };
                let Ok(()) = this.update(cx, |v, cx| {
                    if !v.following_activity() {
                        return;
                    }
                    last = stamp;
                    if v.mcp_log != entries {
                        v.set_activity(entries);
                        cx.notify();
                    }
                }) else { break };
            }
        })
    }

    fn following_activity(&self) -> bool {
        self.activity_scroll.max_offset().y + self.activity_scroll.offset().y <= px(1.)
    }

    fn set_activity(&mut self, entries: Vec<(u64, Line)>) {
        self.activity_scroll.scroll_to_bottom();
        self.mcp_log = entries;
    }

    /// Reads the logs again.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let filter = self.search.read(cx).value().to_string();
        self.entries = match &self.history {
            Some(h) => h.search_all(filter.trim(), SHOWN).map_err(|e| e.to_string()),
            None => Err("The history file couldn't be opened.".into()),
        };
        self.app_log = log::tail(&log::path("app"), SHOWN);
        self.set_activity(activity::read(&log::path("mcp")));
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
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.installing = None;
                if let Err(e) = result {
                    this.client_error = Some((client, e));
                }
                this.reload(cx);
            });
        });
        self.installing = Some((client, task));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let path = settings::default_path();
        // Saving a theme must not restore permissions changed by another window.
        if self.draft.agents == self.saved.agents {
            let agents = settings::load(&path).agents;
            self.saved.agents = agents;
            self.draft.agents = agents;
        }
        if let Err(e) = settings::save(&path, &self.draft) {
            crate::report(format!("couldn't save settings: {e}"));
            self.app_log = log::tail(&log::path("app"), SHOWN);
            self.save_failed = true;
            cx.notify();
            return;
        }
        self.save_failed = false;
        if self.draft.vim != self.saved.vim {
            crate::vim::set(self.draft.vim, cx);
        }
        if self.draft.shortcuts != self.saved.shortcuts {
            shortcuts::apply(&self.draft.shortcuts, cx);
        }
        self.saved = self.draft.clone();
        cx.notify();
    }

    /// Restore the saved appearance and drop all unsaved choices.
    pub fn discard(&mut self, cx: &mut Context<Self>) {
        if self.draft.theme != self.saved.theme {
            crate::theme::preview(self.saved.theme.clone(), cx);
        }
        let fonts_changed = self.draft.fonts != self.saved.fonts;
        self.save_failed = false;
        self.recording = None;
        self.draft = self.saved.clone();
        if fonts_changed {
            self.preview_fonts(cx);
        }
        cx.notify();
    }

    /// Closing without saving also ends the live preview.
    fn close(&mut self, cx: &mut Context<Self>) {
        self.discard(cx);
        cx.emit(Close);
    }

    /// `themes`: the names to choose from, besides following the system.
    fn general(view: Entity<Self>, themes: Vec<SharedString>) -> SettingPage {
        let theme = SettingField::scrollable_dropdown(
            std::iter::once(("".into(), "System".into()))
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
        let switch = |get: fn(&Prefs) -> bool, set: fn(&mut Prefs, bool)| {
            let (shown, changed) = (view.clone(), view.clone());
            SettingField::switch(
                move |cx| get(&shown.read(cx).draft),
                move |on, cx| changed.update(cx, |v, cx| {
                    set(&mut v.draft, on);
                    cx.notify();
                }),
            )
        };
        let vim = switch(|p| p.vim, |p, on| p.vim = on);
        let updates = switch(|p| p.check_updates, |p, on| p.check_updates = on);
        let preview = {
            let view = view.clone();
            SettingItem::render(move |_, _, cx| view.read(cx).render_preview(cx))
        };
        SettingPage::new("General")
            .group(
                SettingGroup::new()
                    .title("Appearance")
                    .item(SettingItem::new("Theme", theme))
                    .item(preview),
            )
            .group(SettingGroup::new().title("Editor").item(SettingItem::new("Vim keys", vim).description("Normal, Insert and Visual modes")))
            .group(
                SettingGroup::new().title("Updates").item(
                    SettingItem::new("Check for updates", updates)
                        .description("Checks GitHub at startup and daily."),
                ),
            )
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
            .child(
                div()
                    .h((crate::fonts::editor_font(cx).1 * 6. + px(22.)).max(px(110.)))
                    .child(crate::fonts::editor(&self.sample_sql, cx).bordered(false).readonly(true).aria_label("Theme preview SQL").size_full()),
            )
            .child(
                div()
                    .h(crate::fonts::row_size(cx).table_row_height() * 5. + px(16.))
                    .border_t_1()
                    .border_color(theme.border)
                    .child(crate::fonts::table(&self.sample_table, cx)),
            )
            .into_any_element()
    }

    fn fonts_page(&mut self, view: Entity<Self>) -> SettingPage {
        use TextRendering::{Grayscale, Subpixel, System};
        let modes = [System, Grayscale, Subpixel];
        let label = |mode| match mode {
            System => "System default",
            Grayscale => "Grayscale",
            Subpixel => "Subpixel",
        };
        let current = self.draft.fonts.rendering;
        let target = view.clone();
        let rendering = SettingField::dropdown(
            modes.into_iter().map(|mode| (label(mode).into(), label(mode).into())).collect(),
            move |_| label(current).into(),
            move |name, cx| {
                if let Some(mode) = modes.into_iter().find(|&mode| label(mode) == name.as_ref()) {
                    target.update(cx, |v, cx| {
                        v.draft.fonts.rendering = mode;
                        v.preview_fonts(cx);
                    });
                }
            },
        );
        SettingPage::new("Fonts").group(
            SettingGroup::new()
                .item(self.font_row(&view, "Interface", Fonts::UI_SIZES, |f| &mut f.ui))
                .item(self.font_row(&view, "SQL editor", Fonts::DATA_SIZES, |f| &mut f.editor))
                .item(self.font_row(&view, "Results table", Fonts::DATA_SIZES, |f| &mut f.table))
                .item(SettingItem::new("Text rendering", rendering))
                .item(SettingItem::render(move |_, _, cx| view.read(cx).render_preview(cx))),
        )
    }

    fn font_row(
        &mut self,
        view: &Entity<Self>,
        label: &'static str,
        range: std::ops::RangeInclusive<u8>,
        pick: fn(&mut Fonts) -> &mut FontChoice,
    ) -> SettingItem {
        let choice = pick(&mut self.draft.fonts).clone();
        let view = view.clone();
        SettingItem::new(label, SettingField::render(move |_, _, _| {
            let family = choice.family.clone();
            let size = choice.size;
            let name = family.clone().unwrap_or_else(|| "Default font".into());
            let pixels = size.map_or_else(|| "Default size".into(), |s| format!("{s} px"));
            let families = view.clone();
            let sizes = view.clone();
            let range = range.clone();
            h_flex().gap_2()
                .child(Button::new("family").small().outline().dropdown_caret(true)
                    .accessibility_label(format!("{label} family: {name}"))
                    .child(div().max_w(px(210.)).truncate().child(name))
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                        let mut menu = menu.scrollable(true).max_h(px(320.));
                        for font in std::iter::once(None).chain(cx.text_system().all_font_names().into_iter().map(Some)) {
                            let view = families.clone();
                            let title = font.clone().unwrap_or_else(|| "Default".into());
                            menu = menu.item(PopupMenuItem::new(title).checked(font == family).on_click(move |_, _, cx| {
                                view.update(cx, |v, cx| {
                                    pick(&mut v.draft.fonts).family = font.clone();
                                    v.preview_fonts(cx);
                                });
                            }));
                        }
                        menu
                    }))
                .child(Button::new("size").small().outline().dropdown_caret(true)
                    .accessibility_label(format!("{label} size: {pixels}")).label(pixels)
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        let mut menu = menu.scrollable(true).max_h(px(320.));
                        for value in std::iter::once(None).chain(range.clone().map(Some)) {
                            let view = sizes.clone();
                            let title = value.map_or_else(|| "Default".into(), |s| format!("{s} px"));
                            menu = menu.item(PopupMenuItem::new(title).checked(value == size).on_click(move |_, _, cx| {
                                view.update(cx, |v, cx| {
                                    pick(&mut v.draft.fonts).size = value;
                                    v.preview_fonts(cx);
                                });
                            }));
                        }
                        menu
                    }))
        }))
    }

    fn preview_fonts(&self, cx: &mut Context<Self>) {
        crate::fonts::preview(self.draft.fonts.clone(), cx);
        self.sample_table.update(cx, |t, cx| t.refresh(cx));
        cx.notify();
    }

    fn agents_page(view: Entity<Self>) -> SettingPage {
        let permissions = view.clone();
        let clients = view.clone();
        let refresh = view.clone();
        SettingPage::new("AI agents")
            .title_suffix(move |_, _| {
                let view = refresh.clone();
                let refresh = Button::new("refresh-agents")
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .accessibility_label("Refresh clients and activity")
                    .tooltip("Refresh clients and activity")
                    .on_click(move |_, _, cx| view.update(cx, |v, cx| v.reload(cx)));
                h_flex().child(refresh).child(log_folder("mcp"))
            })
            .group(SettingGroup::new().title("SQL access").item(SettingItem::render(move |_, _, cx| {
                let view = permissions.clone();
                let selected = view.read(cx).draft.agents;
                let modes = [
                    (Guard::Strict, Access::Scratchpad.label(), "Only you can run SQL"),
                    (Guard::Reads, Access::ReadOnly.label(), "Agents can read. Writes need your approval."),
                    (Guard::Off, Access::ReadWrite.label(), "Agents can write and change schemas on writable connections"),
                ];
                v_flex()
                    .gap_2()
                    .child(
                        RadioGroup::horizontal("agent-access")
                            .selected_index(modes.iter().position(|m| m.0 == selected))
                            .children(modes.map(|(_, label, hint)| Radio::new(label).label(label).tooltip(hint)))
                            .on_change(move |ix, _, cx| view.update(cx, |v, cx| {
                                v.draft.agents = modes[*ix].0;
                                cx.notify();
                            })),
                    )
                    .when(selected == Guard::Off, |d| {
                        d.child(div().text_sm().text_color(cx.theme().danger)
                            .child(crate::connection_form::WRITE_WARNING))
                    })
            })))
            .group(SettingGroup::new().title("Clients").item(SettingItem::render(move |_, _, cx| render_clients(&clients, cx))))
            .group(SettingGroup::new().title("Activity").item(SettingItem::render(move |_, _, cx| {
                let v = view.read(cx);
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(v.render_filters(&view, cx))
                    .child(v.render_activity(cx))
                    .child(div().text_xs().text_color(cx.theme().foreground.opacity(0.75)).child(
                        "Client names are unverified. Logs omit text values, comments, passwords and quoted database error details.",
                    ))
                    .into_any_element()
            })))
    }

    /// A menu for each thing the activity can be narrowed by.
    fn render_filters(&self, view: &Entity<Self>, cx: &App) -> impl IntoElement {
        fn menu<T: Clone + PartialEq + 'static>(
            (id, any): (&'static str, &'static str),
            options: Vec<(SharedString, T)>,
            chosen: &Option<T>,
            pick: fn(&mut Filter) -> &mut Option<T>,
            view: &Entity<SettingsView>,
        ) -> AnyElement {
            let label = options.iter().find(|(_, v)| Some(v) == chosen.as_ref()).map_or(any.into(), |(l, _)| l.clone());
            let (view, chosen) = (view.clone(), chosen.clone());
            Button::new(id)
                .small()
                .outline()
                .dropdown_caret(true)
                .accessibility_label(format!("{id}: {label}"))
                .child(div().max_w(px(150.)).truncate().child(label))
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.scrollable(true).max_h(px(320.));
                    let all = std::iter::once((SharedString::from(any), None)).chain(options.iter().map(|(l, v)| (l.clone(), Some(v.clone()))));
                    for (label, value) in all {
                        let view = view.clone();
                        menu = menu.item(PopupMenuItem::new(label).checked(value == chosen).on_click(move |_, _, cx| {
                            view.update(cx, |v, cx| {
                                *pick(&mut v.filter) = value.clone();
                                v.activity_scroll.scroll_to_bottom();
                                cx.notify();
                            });
                        }));
                    }
                    menu
                })
                .into_any_element()
        }
        let texts = |get: fn(&Line) -> Option<&str>, chosen: &Option<String>| -> Vec<(SharedString, String)> {
            // One chosen stays listed when the log rolls over.
            let all: std::collections::BTreeSet<&str> = self.mcp_log.iter().filter_map(|(_, l)| get(l)).chain(chosen.as_deref()).collect();
            all.into_iter().map(|s| (s.to_string().into(), s.to_string())).collect()
        };
        let f = &self.filter;
        let outcomes = Outcome::ALL.into_iter().map(|o| (o.label().into(), o)).collect();
        h_flex()
            .flex_wrap()
            .gap_2()
            .child(menu(("Client", "Any client"), texts(Line::client, &f.client), &f.client, |f| &mut f.client, view))
            .child(menu(("Connection", "Any connection"), texts(Line::connection, &f.connection), &f.connection, |f| &mut f.connection, view))
            .child(menu(("Tool", "Any tool"), texts(Line::tool, &f.tool), &f.tool, |f| &mut f.tool, view))
            .child(menu(("Outcome", "Any outcome"), outcomes, &f.outcome, |f| &mut f.outcome, view))
            .when(*f != Filter::default(), |row| {
                let view = view.clone();
                row.child(Button::new("clear-filters").small().ghost().label("Clear").on_click(move |_, _, cx| {
                    view.update(cx, |v, cx| {
                        v.filter = Filter::default();
                        v.activity_scroll.scroll_to_bottom();
                        cx.notify();
                    });
                }))
            })
            .text_color(cx.theme().foreground)
    }

    fn render_activity(&self, cx: &App) -> AnyElement {
        let mut shown: Vec<_> = self.mcp_log.iter().filter(|(_, line)| self.filter.matches(line)).take(SHOWN).collect();
        shown.reverse();
        let theme = cx.theme();
        let dim = theme.foreground.mix(theme.muted, 0.30);
        v_flex()
            .id("agent-output")
            .role(Role::Log)
            .aria_label("Agent activity")
            .w_full()
            .max_h(px(240.))
            .overflow_y_scroll()
            .track_scroll(&self.activity_scroll)
            .bg(theme.muted)
            .p_2()
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .line_height(px(18.))
            .when(shown.is_empty(), |d| {
                d.text_color(dim).child(if self.mcp_log.is_empty() { "No activity yet." } else { "No matching activity." })
            })
            .children(shown.into_iter().map(|(time, line)| {
                let (line, client) = activity_line(*time, line);
                div().flex_shrink_0().child(StyledText::new(line).with_highlights([
                    (0..client.start, HighlightStyle { color: Some(dim), ..Default::default() }),
                    (client, HighlightStyle { color: Some(theme.link), ..Default::default() }),
                ]))
            }))
            .test_support()
            .into_any_element()
    }

    fn shortcuts_page(view: Entity<Self>) -> SettingPage {
        SettingPage::new("Shortcuts").group(SettingGroup::new().item(SettingItem::render(move |_, _, cx| view.read(cx).render_shortcuts(&view, cx))))
    }

    /// The next key pressed goes to `command`.
    fn record(&mut self, command: usize, cx: &mut Context<Self>) {
        // Shortcuts would act on the key first. Stopped here, it still reaches the
        // view's key handler, which records it.
        let _no_shortcuts = cx.intercept_keystrokes(|_, _, cx| cx.stop_propagation());
        self.recording = Some(Recording { command, refused: false, _no_shortcuts });
        cx.notify();
    }

    fn recorded(&mut self, key: &Keystroke, cx: &mut Context<Self>) {
        let Some(recording) = &mut self.recording else { return };
        if shortcuts::types_text(key) {
            recording.refused = true;
        } else {
            let command = recording.command;
            self.recording = None;
            if key.key != "escape" || key.modifiers.modified() {
                // What typing it would insert isn't part of the shortcut.
                self.set_shortcut(command, Some(&Keystroke { key_char: None, ..key.clone() }), cx);
            }
        }
        cx.notify();
    }

    fn set_shortcut(&mut self, command: usize, key: Option<&Keystroke>, cx: &mut Context<Self>) {
        let os = cx.platform_info().os;
        shortcuts::change(&mut self.draft.shortcuts, &shortcuts::commands(os)[command], key, os);
        cx.notify();
    }

    fn render_shortcuts(&self, view: &Entity<Self>, cx: &App) -> AnyElement {
        let os = cx.platform_info().os;
        let all = shortcuts::bound(&self.draft.shortcuts, os);
        let built_in = &cx.global::<shortcuts::Shortcuts>().built_in;
        let query = self.shortcut_search.read(cx).value();
        let rows: Vec<_> = (0..all.len())
            .filter(|&ix| shortcuts::matches(&all[ix], &query))
            .map(|ix| self.render_shortcut(ix, &all[ix], shortcuts::conflict(ix, &all, built_in, self.draft.vim, os), view, cx))
            .collect();
        let none = rows.is_empty();
        v_flex()
            .w_full()
            .gap_1()
            .child(div().pb_1().child(Input::new(&self.shortcut_search).small().cleanable(true).aria_label("Search shortcuts")))
            .children(rows)
            .when(none, |list| list.child(div().text_sm().text_color(cx.theme().muted_foreground).child("No matching shortcuts.")))
            .into_any_element()
    }

    fn render_shortcut(&self, ix: usize, row: &shortcuts::Bound, conflict: Option<String>, view: &Entity<Self>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let label = row.command.label;
        let recording = self.recording.as_ref().filter(|r| r.command == ix);
        let keys = row.key.as_ref().map(kbd::Kbd::format);
        let (detail, color) = match (recording, conflict) {
            (Some(Recording { refused: true, .. }), _) => ("That key types text. Add Ctrl, Alt or Cmd.".into(), theme.danger),
            (Some(_), _) => ("Esc cancels".into(), theme.muted_foreground),
            (None, Some(conflict)) => (conflict, theme.danger),
            (None, None) => (row.command.place.label().into(), theme.muted_foreground),
        };
        let act = |act: fn(&mut Self, usize, &mut Context<Self>)| {
            let view = view.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| view.update(cx, |v, cx| act(v, ix, cx))
        };
        let away = view.clone();
        h_flex()
            .id(("shortcut", ix))
            .gap_1()
            .py_1()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().truncate().child(label))
                    .child(div().text_xs().text_color(color).child(detail)),
            )
            .child(
                Button::new(("record", ix))
                    .small()
                    .outline()
                    .min_w(px(130.))
                    .selected(recording.is_some())
                    .label(match (recording, &keys) {
                        (Some(_), _) => "Press keys…".into(),
                        (None, Some(keys)) => keys.clone(),
                        (None, None) => "None".into(),
                    })
                    .accessibility_label(format!("Change shortcut for {label}: {}", keys.as_deref().unwrap_or("none")))
                    .tooltip("Change")
                    .on_click(act(Self::record)),
            )
            .child(
                Button::new(("remove-shortcut", ix))
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .accessibility_label(format!("Remove shortcut for {label}"))
                    .tooltip("Remove")
                    .disabled(row.key.is_none())
                    .on_click(act(|v, ix, cx| v.set_shortcut(ix, None, cx))),
            )
            .child(
                Button::new(("reset-shortcut", ix))
                    .small()
                    .ghost()
                    .icon(IconName::Undo2)
                    .accessibility_label(format!("Reset shortcut for {label}"))
                    .tooltip("Reset to default")
                    .disabled(!row.changed)
                    .on_click(act(|v, ix, cx| {
                        v.draft.shortcuts.remove(shortcuts::commands(cx.platform_info().os)[ix].id());
                        cx.notify();
                    })),
            )
            // Otherwise it would go on taking keys, out of sight.
            .when(recording.is_some(), |row| {
                row.on_mouse_down_out(move |_, _, cx| away.update(cx, |v, cx| {
                    v.recording = None;
                    cx.notify();
                }))
            })
            .into_any_element()
    }

    fn history_page(view: Entity<Self>) -> SettingPage {
        SettingPage::new("Query history")
            .description("All connections. Click a statement to copy it.")
            .group(SettingGroup::new().item(SettingItem::render(move |_, _, cx| view.read(cx).render_history(cx))))
    }

    fn app_log_page(view: Entity<Self>) -> SettingPage {
        SettingPage::new("App log")
            .title_suffix(|_, _| log_folder("app"))
            .group(SettingGroup::new().item(SettingItem::render(move |_, _, cx| render_log(&view.read(cx).app_log, "No log entries.", cx))))
    }

    fn render_history(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (muted, danger, hover) = (theme.muted_foreground, theme.danger, theme.list_hover);
        let mono = theme.mono_font_family.clone();
        let now = history::now();
        let list = match &self.entries {
            Err(e) => div().text_color(danger).child(format!("Couldn't read the history: {e}")).into_any_element(),
            Ok(entries) if entries.is_empty() => div().text_color(muted).child("No queries yet.").into_any_element(),
            Ok(entries) => v_flex()
                .children(entries.iter().enumerate().map(|(i, (conn, e))| {
                    let first: String = e.sql.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(160).collect();
                    let outcome = match (&e.error, e.rows) {
                        (Some(err), _) => err.lines().next().unwrap_or("").to_string(),
                        (None, Some(rows)) => yadbc_core::row_count(rows),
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
}

fn log_folder(name: &'static str) -> Button {
    let path = log::path(name);
    Button::new(SharedString::from(format!("show-{name}-log")))
        .small()
        .ghost()
        .icon(IconName::FolderOpen)
        .accessibility_label("Show log in folder")
        .tooltip(format!("Show in folder · {}", path.display()))
        .on_click(move |_, _, cx| cx.reveal_path(&path))
}

/// Log entries, newest first.
fn render_log(entries: &[(u64, String)], empty: &'static str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.foreground.opacity(0.75);
    let now = history::now();
    if entries.is_empty() {
        return div().text_sm().text_color(muted).child(empty).into_any_element();
    }
    v_flex()
        .w_full()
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
}

/// A time in full, in UTC as the log files have it.
pub fn stamp(time: u64) -> String {
    i64::try_from(time).ok().and_then(|s| jiff::Timestamp::from_second(s).ok()).map_or_else(|| time.to_string(), |t| t.to_string())
}

/// An entry as text, and where its client is in it.
fn activity_line(time: u64, line: &Line) -> (String, std::ops::Range<usize>) {
    let stamp = stamp(time);
    let start = stamp.len() + 1;
    let (client, rest) = match line {
        Line::Entry(e) => {
            let place = e.connection.as_ref().map(|c| e.database.as_ref().map_or(c.clone(), |d| format!("{c} / {d}")));
            let parts = [Some(e.tool.clone()), place, Some(e.outcome.label().to_string()), e.sql.clone(), e.error.clone()];
            (e.client.as_str(), parts.into_iter().flatten().collect::<Vec<_>>().join(" · "))
        }
        // As written, including any separators in its SQL.
        Line::Text(text) => match text.split_once(" · ") {
            Some((client, call)) => (client, call.to_string()),
            None => return (format!("{stamp} {text}"), start..start),
        },
    };
    (format!("{stamp} [{client}] {rest}"), start..start + client.len() + 2)
}

/// When `client` last called a tool, from the activity log (newest first).
fn last_used(client: Client, log: &[(u64, Line)]) -> Option<u64> {
    log.iter().find(|(_, l)| l.client() == Some(client.label()) && l.tool() != Some(REVIEW)).map(|(time, _)| *time)
}

/// Each client: whether yadbc is set up in it, and the button to change that.
fn render_clients(view: &Entity<SettingsView>, cx: &App) -> AnyElement {
    let v = view.read(cx);
    let theme = cx.theme();
    let (muted, danger) = (theme.foreground.opacity(0.75), theme.danger);
    let Some(program) = v.program.clone() else {
        return div().text_color(danger).child("Couldn't find the yadbc executable.").into_any_element();
    };
    let now = history::now();
    v_flex()
        .w_full()
        .gap_1()
        .children(v.clients.iter().map(|&(client, ref status)| {
            let (state, action) = match status {
                Status::Absent => ("Not detected".to_string(), None),
                Status::NotInstalled => ("Not configured".to_string(), Some(("Install", true))),
                Status::Installed => ("Configured".to_string(), Some(("Remove", false))),
                Status::Elsewhere(other) => (format!("Uses {other}"), Some(("Update", true))),
            };
            let used = last_used(client, &v.mcp_log).map(|t| format!(" · last used {}", ago(now.saturating_sub(t)))).unwrap_or_default();
            let error = v.client_error.as_ref().filter(|(c, _)| *c == client).map(|(_, e)| e.clone());
            let id = client.label().to_lowercase().replace(' ', "-");
            let busy = v.installing.as_ref().is_some_and(|(c, _)| *c == client);
            let details = format!("{state}{used}");
            v_flex()
                .py_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .flex_wrap()
                                .gap_x_2()
                                .child(div().w(px(120.)).text_sm().font_weight(FontWeight::MEDIUM).child(client.label()))
                                .child(div().id(("status", client as usize)).min_w_0().text_xs().text_color(muted).truncate()
                                    .child(details.clone())
                                    .tooltip(move |window, cx| Tooltip::new(details.clone()).build(window, cx))),
                        )
                        .when_some(action, |row, (label, install)| {
                            let view = view.clone();
                            row.child(
                                Button::new(SharedString::from(format!("{}-{id}", label.to_lowercase())))
                                    .small()
                                    .w(px(72.))
                                    .loading(busy)
                                    .disabled(v.installing.is_some())
                                    .tooltip(format!("{label} now for {}", client.label()))
                                    .label(label)
                                    .accessibility_label(format!("{label} for {}", client.label()))
                                    .on_click(move |_, _, cx| view.update(cx, |v, cx| v.set_installed(client, install, cx))),
                            )
                        })
                        .child(
                            Clipboard::new(SharedString::from(format!("copy-{id}")))
                                .small()
                                .value(client.by_hand(&program))
                                .accessibility_label(format!("Copy setup for {}", client.label()))
                                .tooltip(format!("Copy setup for {}", client.label())),
                        ),
                )
                .when_some(error, |d, e| d.child(div().text_xs().text_color(danger).child(e)))
        }))
        .when(v.clients.iter().any(|(_, s)| *s == Status::Installed), |list| {
            list.child(div().pt_1().text_xs().text_color(muted).child("Restart clients after setup."))
        })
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
            .page(self.fonts_page(view.clone()))
            .page(Self::shortcuts_page(view.clone()))
            .page(Self::agents_page(view.clone()))
            .page(Self::history_page(view.clone()))
            .page(Self::app_log_page(view));
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("SettingsView")
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if this.recording.is_some() {
                    this.recorded(&ev.keystroke, cx);
                    cx.stop_propagation();
                } else if ev.keystroke.key == "escape" {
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
                        let (color, message) = if self.save_failed {
                            (cx.theme().danger, "Couldn't save settings. See App log.")
                        } else {
                            (cx.theme().foreground.opacity(0.75), "Unsaved changes")
                        };
                        bar.child(div().text_xs().mr_1().text_color(color).child(message))
                            .child(Button::new("discard-settings").small().ghost().label("Discard").on_click(cx.listener(|this, _, _, cx| this.discard(cx))))
                            .child(Button::new("save-settings").small().primary().label("Save").on_click(cx.listener(|this, _, _, cx| this.save(cx))))
                    }),
            )
            .child(div().flex_1().min_h_0().child(settings))
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: that brings in GPUI's own `test`.
    use super::{Client, activity_line, last_used};
    use yadbc_core::activity::{Entry, Line, Outcome, REVIEW};

    fn entry(tool: &str) -> Line {
        Line::Entry(Entry {
            client: "Codex".into(),
            tool: tool.into(),
            connection: Some("shop".into()),
            database: Some("archive".into()),
            outcome: Outcome::Failed,
            sql: Some("select '…'".into()),
            error: Some("no".into()),
        })
    }

    #[test]
    fn activity_reads_the_same_from_entries_and_older_text() {
        assert_eq!(activity_line(0, &entry("run_query")).0, "1970-01-01T00:00:00Z [Codex] run_query · shop / archive · Failed · select '…' · no");
        let old = |text: &str| Line::Text(text.into());
        assert_eq!(
            activity_line(0, &old("Codex · run_query · shop · select 'a · b'")).0,
            "1970-01-01T00:00:00Z [Codex] run_query · shop · select 'a · b'"
        );
        let (line, client) = activity_line(1, &old("Tést · list_tables"));
        assert_eq!(&line[client], "[Tést]");
        assert!(activity_line(u64::MAX, &old("older entry")).0.ends_with(" older entry"));
    }

    #[test]
    fn deciding_on_a_proposal_is_not_the_client_using_yadbc() {
        let log = [(9, entry(REVIEW)), (5, entry("run_query")), (2, entry("list_tables"))];
        assert_eq!(last_used(Client::Codex, &log), Some(5));
        assert_eq!(last_used(Client::Cursor, &log), None);
    }
}
