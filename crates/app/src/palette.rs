//! The keyboard palette: quick open (Cmd/Ctrl+P) and commands (Cmd/Ctrl+Shift+P).
//! [`crate::quick_open`] decides what matches; this draws it and carries out the choice.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::base::actions::Cancel;
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::input::Enter;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yadbc_core::connections::{self, Connection, Saved};
use yadbc_core::{history, scripts};

use crate::query_view::{
    BeginTransaction, CommitTransaction, CopySelection, ExplainSql, FollowReference, FormatSql, GoBack, GoForward, PreviewCell, RollbackTransaction, RunAll,
    RunStatement,
};
use crate::quick_open::{self, Item, Kind, Place, Target};
use crate::workspace::{CloseConnection, CloseTab, NewTab, NextTab, PrevTab, ReloadSchema, ShowHistory, ShowSchema, ShowScripts, Workspace};
use crate::{OpenSettings, ReviewProposals, Screen, Shell, theme};

actions!(yadbc, [QuickOpen, ShowCommands, NewConnection, ToggleVim, ChangeTheme]);

/// Rows shown; typing more reaches the rest.
const SHOWN: usize = 50;
/// The newest history entries searched, per open connection.
const HISTORY: usize = 200;

pub fn bind_keys(cx: &mut App) {
    let mac = cfg!(target_os = "macos");
    cx.bind_keys([
        KeyBinding::new(if mac { "cmd-p" } else { "ctrl-p" }, QuickOpen, None),
        KeyBinding::new(if mac { "cmd-shift-p" } else { "ctrl-shift-p" }, ShowCommands, None),
    ]);
}

/// A command's name, its action, and the action whose shortcut it shows: its
/// own, except for the runs, which the editor binds as its Enter.
type Listed = (&'static str, Box<dyn Action>, Box<dyn Action>);

fn commands() -> Vec<Listed> {
    fn own(label: &'static str, action: impl Action) -> Listed {
        (label, action.boxed_clone(), Box::new(action))
    }
    vec![
        ("Run statement", Box::new(RunStatement), Box::new(Enter { secondary: true, shift: false })),
        ("Run all statements", Box::new(RunAll), Box::new(Enter { secondary: true, shift: true })),
        own("Explain statement", ExplainSql),
        own("Format SQL", FormatSql),
        own("Begin transaction", BeginTransaction),
        own("Commit transaction", CommitTransaction),
        own("Roll back transaction", RollbackTransaction),
        own("New query tab", NewTab),
        own("Close tab", CloseTab),
        own("Next tab", NextTab),
        own("Previous tab", PrevTab),
        own("Go to connection, table or script", QuickOpen),
        own("Copy selected cells", CopySelection),
        own("Preview cell", PreviewCell),
        own("Follow foreign key", FollowReference),
        own("Back to previous table", GoBack),
        own("Forward to next table", GoForward),
        own("Show schema", ShowSchema),
        own("Show history", ShowHistory),
        own("Show scripts", ShowScripts),
        own("Reload schema", ReloadSchema),
        own("Open another connection", NewConnection),
        own("Close connection", CloseConnection),
        own("Toggle Vim keys", ToggleVim),
        own("Change theme", ChangeTheme),
        own("Review agent proposals", ReviewProposals),
        own("Open settings", OpenSettings),
    ]
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Open,
    Commands,
    /// Each theme shows as it's highlighted; Enter keeps it.
    Themes,
}

/// An item was chosen; the palette has closed and focus is back where it was.
struct Picked {
    target: Target,
    workspace: Option<Entity<Workspace>>,
}

pub struct Palette {
    mode: Mode,
    state: Entity<CommandState>,
    /// The open connections, active one first: what an item's `source` counts.
    workspaces: Vec<Entity<Workspace>>,
    /// The commands that did something where focus was, and their shortcuts.
    commands: Vec<Item>,
    actions: Vec<Box<dyn Action>>,
    keys: Vec<Option<Kbd>>,
    /// Connections, databases and what's in them.
    catalog: Vec<Item>,
    /// Scripts and history, read from disk after the palette shows.
    files: Vec<Item>,
    themes: Vec<Item>,
    /// The theme to go back to unless another is chosen; `None` when not choosing.
    theme_before: Option<Option<String>>,
    /// The rows showing, best first.
    found: Rc<Vec<Item>>,
    /// A schema is still loading, so a table may be missing.
    loading: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Picked> for Palette {}

impl Palette {
    fn search(&mut self, cx: &mut Context<Self>) {
        let query = self.state.read(cx).query(cx);
        let best = |items: &[Item], limit| -> Vec<Item> { quick_open::rank(items, &query, limit).into_iter().map(|i| items[i].clone()).collect() };
        let find = |items: &[Item]| best(items, SHOWN);
        self.found = Rc::new(match self.mode {
            Mode::Commands => find(&self.commands),
            // The best of each, then the best of those: no copy of a large catalog.
            Mode::Open => find(&[find(&self.catalog), find(&self.files)].concat()),
            // All of them, to go through with the arrows.
            Mode::Themes => best(&self.themes, self.themes.len()),
        });
        cx.notify();
    }

    /// Changes what the palette lists; its own shortcut closes it.
    fn switch(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == mode {
            return self.close(window, cx);
        }
        self.restore_theme(cx);
        self.mode = mode;
        self.state.update(cx, |s, cx| {
            s.set_query("", window, cx);
            // With nothing typed, the highlight would stay on the old list's row.
            s.set_selected_index(Some(IndexPath::default()), window, cx);
        });
        if mode == Mode::Themes {
            self.list_themes(cx);
        }
        self.search(cx);
    }

    /// Closes without choosing anything.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_theme(cx);
        window.close_dialog(cx);
    }

    fn list_themes(&mut self, cx: &App) {
        let current = theme::chosen(cx);
        self.themes = quick_open::themes(theme::names(cx).into_iter().map(String::from), current.as_deref());
        self.theme_before = Some(current);
    }

    /// Shows the highlighted theme, or the one before when nothing matches.
    fn try_theme(&self, row: usize, cx: &mut Context<Self>) {
        // Not choosing, or already closed and fading out under the mouse.
        let Some(before) = &self.theme_before else { return };
        let theme = match self.found.get(row).map(|i| &i.target) {
            Some(Target::Theme(theme)) => theme,
            _ => before,
        };
        if theme::chosen(cx) != *theme {
            theme::preview(theme.clone(), cx);
        }
    }

    fn restore_theme(&mut self, cx: &mut Context<Self>) {
        if let Some(before) = self.theme_before.take()
            && theme::chosen(cx) != before
        {
            theme::preview(before, cx);
        }
    }

    fn pick(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.found.get(row) else { return };
        let (target, source) = (item.target.clone(), item.source);
        if let Target::Command(i) = target {
            let action = self.actions[i].boxed_clone();
            // Still the palette: only what it lists changes.
            if action.partial_eq(&QuickOpen) {
                return self.switch(Mode::Open, window, cx);
            }
            if action.partial_eq(&ChangeTheme) {
                return self.switch(Mode::Themes, window, cx);
            }
            // Focus goes back first, so the command reaches what it would from the keyboard.
            window.close_dialog(cx);
            return window.dispatch_action(action, cx);
        }
        if let Target::Theme(theme) = target {
            self.theme_before = None;
            theme::choose(theme, cx);
            return window.close_dialog(cx);
        }
        window.close_dialog(cx);
        cx.emit(Picked { target, workspace: source.and_then(|i| self.workspaces.get(i).cloned()) });
    }
}

fn icon(kind: Kind) -> &'static str {
    match kind {
        Kind::Command => "chevron-right",
        Kind::Connection => "server",
        Kind::Script => "file-code",
        Kind::Table => "table",
        Kind::View => "eye",
        Kind::Function => "square-function",
        Kind::Database => "database",
        Kind::Schema => "folder",
        Kind::History => "clock",
        Kind::Theme => "palette",
    }
}

/// A row: what it is, its name, then where it is or its shortcut.
fn render_item(item: &Item, keys: Option<Kbd>, cx: &App) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_2()
        .child(Icon::empty().path(format!("icons/{}.svg", icon(item.kind))).small().flex_shrink_0().text_color(muted))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when(item.kind == Kind::History, |d| d.font_family(cx.theme().mono_font_family.clone()).text_xs())
                .child(item.name.clone()),
        )
        // Tells two tables of the same name apart, so a long name can't push it out.
        .when(!item.place.text.is_empty(), |row| {
            row.child(div().flex_shrink_0().max_w(relative(0.5)).truncate().text_xs().text_color(muted).child(item.place.text.clone()))
        })
        .children(keys)
        .into_any_element()
}

impl Render for Palette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (view, picked, highlighted) = (cx.entity().downgrade(), cx.entity().downgrade(), cx.entity().downgrade());
        let rows = (0..self.found.len()).map(|i| {
            let item = &self.found[i];
            let keys = match item.target {
                Target::Command(c) => self.keys[c].clone(),
                _ => None,
            };
            let label = match item.kind {
                Kind::Command => item.name.clone(),
                kind if item.place.text.is_empty() => format!("{}, {}", item.name, kind.label()),
                kind => format!("{}, {}, {}", item.name, kind.label(), item.place.text),
            };
            let found = self.found.clone();
            CommandItem::new().label(label).child(move |_, cx| render_item(&found[i], keys.clone(), cx))
        });
        let (placeholder, label) = match self.mode {
            Mode::Open => ("Go to a connection, table, script…", "Quick open"),
            Mode::Commands => ("Run a command…", "Commands"),
            Mode::Themes => ("Choose a theme…", "Themes"),
        };
        let empty = if self.loading && self.mode == Mode::Open { "Loading the schema…" } else { "Nothing matches." };
        div()
            .w_full()
            // One Escape closes it, whatever is typed.
            .capture_action(cx.listener(|this, _: &Cancel, window, cx| {
                this.close(window, cx);
                cx.stop_propagation();
            }))
            // The dialog's own way of closing on a click outside leaves nothing
            // focused for a moment, and the shell would take the focus for good.
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close(window, cx)))
            .on_action(cx.listener(|this, _: &QuickOpen, window, cx| this.switch(Mode::Open, window, cx)))
            .on_action(cx.listener(|this, _: &ShowCommands, window, cx| this.switch(Mode::Commands, window, cx)))
            .child(
                Command::new(&self.state)
                    .bordered(false)
                    // The dialog frames it but doesn't clip its corners.
                    .rounded(cx.theme().radius_lg)
                    .large()
                    // `quick_open::rank` has already chosen and ordered them.
                    .filterable(false)
                    .items(rows)
                    .placeholder(placeholder)
                    .aria_label(label)
                    .max_h(px(400.))
                    .empty(move |_, _, cx| div().p_3().text_sm().text_color(cx.theme().muted_foreground).child(empty))
                    .on_query(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.search(cx);
                            // Typing highlights the first match, which `on_select`
                            // doesn't report when the first row already was.
                            this.try_theme(0, cx);
                        });
                    })
                    .on_select(move |ix, _, cx| {
                        let _ = highlighted.update(cx, |this, cx| this.try_theme(ix.row, cx));
                    })
                    .on_confirm(move |ix, window, cx| {
                        let _ = picked.update(cx, |this, cx| this.pick(ix.row, window, cx));
                    }),
            )
    }
}

/// A connection's name, with its group: "local" can be in two projects.
fn connection_name(name: &str, connection: Option<&Connection>, saved: &Saved) -> String {
    match connection.and_then(|c| saved.group_of(c)) {
        Some(group) => format!("{} / {name}", group.name),
        None => name.to_string(),
    }
}

/// The database a saved connection opens: a file's name, or the server's database.
fn database_of(connection: &Connection) -> String {
    match &connection.kind {
        connections::Kind::Sqlite { path } => std::path::Path::new(path).file_name().map_or(path.clone(), |f| f.to_string_lossy().into_owned()),
        kind => kind.server().map_or(String::new(), |s| s.database.clone()),
    }
}

impl Shell {
    pub(crate) fn open_palette(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        // Focus on something that's gone would leave commands nowhere to go.
        if window.focused(cx).is_none_or(|f| !f.is_rendered(window)) {
            self.focus.focus(window, cx);
        }
        // Asked now, while focus is still where the command would go.
        let focused = window.focused(cx);
        let everywhere = Place::new(&[], None);
        let (mut commands, mut actions, mut keys) = (vec![], vec![], vec![]);
        for (label, action, shown) in self::commands() {
            if window.is_action_available(action.as_ref(), cx) {
                commands.push(Item::new(Kind::Command, label, &everywhere, None, Target::Command(actions.len())));
                actions.push(action);
                keys.push(focused.as_ref().and_then(|f| Kbd::binding_for_action_in(shown.as_ref(), f, window)));
            }
        }

        let mut order: Vec<usize> = (0..self.open.len()).collect();
        // Equal matches keep this order.
        order.sort_by_key(|i| *i != self.active);
        let workspaces: Vec<Entity<Workspace>> = order.iter().map(|i| self.open[*i].workspace.clone()).collect();
        let state = cx.new(|cx| CommandState::new(window, cx));
        let palette = cx.new(|_| Palette {
            mode,
            state: state.clone(),
            workspaces: workspaces.clone(),
            commands,
            actions,
            keys,
            catalog: vec![],
            files: vec![],
            themes: vec![],
            theme_before: None,
            found: Rc::default(),
            loading: false,
            _subscriptions: vec![],
        });
        let mut subscriptions = vec![cx.subscribe_in(&palette, window, |this, _, ev: &Picked, window, cx| {
            this.go_to(ev.target.clone(), ev.workspace.clone(), window, cx);
        })];
        // Tables of a schema that's still loading turn up when it's done.
        let loading: Vec<_> = workspaces.iter().filter_map(|w| w.read(cx).loading_schema(cx)).collect();
        for schema in loading {
            let palette = palette.downgrade();
            subscriptions.push(cx.observe(&schema, move |this, _, cx| {
                if let Some(palette) = palette.upgrade() {
                    this.fill_palette(&palette, cx);
                }
            }));
        }
        palette.update(cx, |p, cx| {
            p._subscriptions = subscriptions;
            if mode == Mode::Themes {
                p.list_themes(cx);
            }
        });
        self.fill_palette(&palette, cx);
        self.read_files(&palette, cx);

        let first = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first.replace(false) {
                state.read(cx).focus_handle(cx).focus(window, cx);
            }
            dialog.w(px(640.)).p_0().close_button(false).overlay_closable(false).child(palette.clone())
        });
    }

    /// Lists the connections and what the open ones have loaded.
    fn fill_palette(&self, palette: &Entity<Palette>, cx: &mut Context<Self>) {
        // Unreadable: the connections screen says why; the open ones still list.
        let saved = connections::load(&connections::default_path()).unwrap_or_default();
        let (mut items, mut loading) = (vec![], false);
        for (source, workspace) in palette.read(cx).workspaces.iter().enumerate() {
            let Some(open) = self.index_of(workspace).map(|i| &self.open[i]) else { continue };
            let name = connection_name(&open.name, open.saved.as_ref(), &saved);
            let database = match open.database.as_ref().map(ToString::to_string).or(open.initial_database.clone()) {
                Some(database) => database,
                // MySQL's schemas already name the database.
                None => open.saved.as_ref().filter(|c| c.kind.server().is_none()).map_or(String::new(), database_of),
            };
            items.push(Item::new(Kind::Connection, name.clone(), &Place::new(&["Open", &database], None), Some(source), Target::Connection));
            let workspace = workspace.read(cx);
            items.extend(workspace.quick_open_items(&[&name, &database], source, cx));
            loading |= workspace.loading_schema(cx).is_some();
        }
        let is_open = |c: &Connection| self.open.iter().any(|o| o.saved.as_ref().is_some_and(|s| s.id == c.id));
        items.extend(saved.connections.iter().filter(|c| !is_open(c)).map(|c| {
            let place = Place::new(&[c.kind.label(), &database_of(c)], None);
            Item::new(Kind::Connection, connection_name(&c.name, Some(c), &saved), &place, None, Target::Saved(c.id.clone()))
        }));
        palette.update(cx, |p, cx| {
            (p.catalog, p.loading) = (items, loading);
            p.search(cx);
        });
    }

    /// Reads the open connections' scripts and recent history, off the UI thread.
    fn read_files(&self, palette: &Entity<Palette>, cx: &mut Context<Self>) {
        let place_of = |item: &Item| (item.source, item.name.clone(), item.place.text.clone());
        // Each open connection's own row has its full name and database.
        let rows = palette.read(cx).catalog.iter().filter(|i| i.target == Target::Connection).map(place_of);
        let sources: Vec<(usize, String, String)> = rows
            .filter_map(|(source, name, place)| {
                let source = source?;
                let workspace = palette.read(cx).workspaces.get(source)?;
                let id = self.open[self.index_of(workspace)?].saved.as_ref()?.id.clone();
                let database = place.strip_prefix("Open").unwrap_or_default();
                Some((source, id, format!("{name}{database}")))
            })
            .collect();
        let log = self.history.clone();
        let read = cx.background_spawn(async move {
            let mut items = vec![];
            for (source, id, place) in sources {
                // `Rc` stays on this thread: the items are built below.
                let scripts = scripts::list(&scripts::dir(&id)).unwrap_or_default();
                let past = log.as_ref().and_then(|h| h.search(&id, "", HISTORY).ok()).unwrap_or_default();
                items.push((source, place, scripts, past));
            }
            items
        });
        let palette = palette.downgrade();
        cx.spawn(async move |_, cx| {
            let read = read.await;
            let _ = palette.update(cx, |palette, cx| {
                for (source, place, scripts, past) in read {
                    palette.files.extend(file_items(source, &place, scripts, past));
                }
                palette.search(cx);
            });
        })
        .detach();
    }

    /// Shows what was picked, over whichever screen is showing.
    fn go_to(&mut self, target: Target, workspace: Option<Entity<Workspace>>, window: &mut Window, cx: &mut Context<Self>) {
        // As closing Settings does: a theme being tried out goes back.
        if let Some((settings, _)) = self.settings.take() {
            settings.update(cx, |s, cx| s.discard(cx));
        }
        if let Target::Saved(id) = target {
            if !matches!(self.screen, Screen::Connections(_)) {
                self.show_connections(window, cx);
            }
            if let Screen::Connections(view) = &self.screen {
                view.update(cx, |v, cx| v.connect(id, window, cx));
            }
            return cx.notify();
        }
        // Closed since the palette opened: nothing to show.
        let Some((ix, workspace)) = workspace.and_then(|w| Some((self.index_of(&w)?, w))) else { return cx.notify() };
        self.activate(ix, window, cx);
        workspace.update(cx, |w, cx| w.open_target(target, window, cx));
    }
}

/// A connection's scripts, then its past statements, each once.
fn file_items(source: usize, place: &str, scripts: Vec<scripts::Script>, past: Vec<history::Entry>) -> Vec<Item> {
    let place = Place::new(&[place], None);
    let mut seen = std::collections::HashSet::new();
    let scripts = scripts.into_iter().map(|s| Item::new(Kind::Script, s.name, &place, Some(source), Target::Script(s.path)));
    let past = past
        .into_iter()
        .filter(|e| seen.insert(e.sql.clone()))
        .map(|e| Item::statement(e.sql, &place, source));
    scripts.chain(past).collect()
}

#[cfg(test)]
mod tests {
    use super::{Kind, icon};
    use gpui_kit::AssetSource as _;

    // An icon that isn't embedded draws nothing, and nothing reports it.
    #[test]
    fn every_kind_has_an_embedded_icon() {
        use Kind::*;
        let kinds = [Command, Connection, Script, Table, View, Function, Database, Schema, History, Theme];
        let embedded = |name: &str| crate::Assets.load(&format!("icons/{name}.svg")).is_ok_and(|found| found.is_some());
        let missing: Vec<&str> = kinds.into_iter().map(icon).filter(|name| !embedded(name)).collect();
        assert!(missing.is_empty(), "add to assets/icons and `Assets`: {missing:?}");
    }
}
