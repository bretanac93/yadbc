//! The keys of every command, and the user's changes to them. The table, what a
//! typed key may be and what it clashes with are plain functions; `Shortcuts`
//! holds what's bound, for the hints beside buttons and in the palette.

use std::collections::BTreeMap;

use gpui_kit::component::input::ShowCompletions;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::{Action, App, Global, KeyBinding, KeyBindingContextPredicate, KeyContext, Keystroke, OperatingSystem};

use crate::palette::{ChangeTheme, NewConnection, QuickOpen, ShowCommands, ToggleVim};
use crate::query_view::{
    BeginTransaction, CommitTransaction, CopySelection, ExplainSql, FollowReference, FormatSql, GoBack, GoForward, PreviewCell, RollbackTransaction, RunAll,
    RunStatement, SearchResults,
};
use crate::workspace::{self, CloseConnection, CloseTab, NewTab, NextTab, PrevTab, ReloadSchema, ShowDiagram, ShowHistory, ShowSchema, ShowScripts};
use crate::{CompareResults, CompareSchemas, OpenSettings, ReviewProposals};

/// Changed keys by command id, as `settings.toml` has them; empty for none.
pub type Changes = BTreeMap<String, String>;

/// Where focus must be for a command's key to work.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Anywhere,
    Connection,
    Editor,
    Results,
}

impl Place {
    fn context(self) -> Option<&'static str> {
        match self {
            Self::Anywhere => None,
            Self::Connection => Some(workspace::CONTEXT),
            Self::Editor => Some("Input && mode == editor"),
            Self::Results => Some("DataTable"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Anywhere => "Anywhere",
            Self::Connection => "Within a connection",
            Self::Editor => "SQL editor",
            Self::Results => "Results",
        }
    }
}

/// What can have focus, for finding keys that mean two things there.
const EDITOR: (&str, &[&str]) = ("in the SQL editor", &["Root", workspace::CONTEXT, "Input mode=editor"]);
const RESULTS: (&str, &[&str]) = ("in the results", &["Root", workspace::CONTEXT, "DataTable"]);
const FIELD: (&str, &[&str]) = ("in text fields", &["Root", workspace::CONTEXT, "Input"]);

fn reaches(predicate: Option<&KeyBindingContextPredicate>, contexts: &[&str]) -> bool {
    let contexts: Vec<KeyContext> = contexts.iter().filter_map(|c| KeyContext::parse(c).ok()).collect();
    predicate.is_none_or(|p| p.depth_of(&contexts).is_some())
}

pub struct Command {
    pub label: &'static str,
    pub action: Box<dyn Action>,
    pub place: Place,
    default: &'static str,
}

impl Command {
    /// Its name in `settings.toml`: the action's, so renaming one loses the user's key.
    pub fn id(&self) -> &'static str {
        self.action.name().rsplit("::").next().unwrap_or_default()
    }

    fn reaches(&self, contexts: &[&str]) -> bool {
        reaches(self.place.context().and_then(|c| KeyBindingContextPredicate::parse(c).ok()).as_ref(), contexts)
    }
}

/// Every command, in the order the palette lists them. `secondary` is Cmd on macOS and
/// Ctrl elsewhere.
pub fn commands(os: OperatingSystem) -> Vec<Command> {
    fn command(label: &'static str, action: impl Action, place: Place, default: &'static str) -> Command {
        Command { label, action: Box::new(action), place, default }
    }
    use Place::*;
    let (back, forward) = if os == OperatingSystem::Mac { ("cmd-[", "cmd-]") } else { ("alt-left", "alt-right") };
    vec![
        command("Run statement", RunStatement, Editor, "secondary-enter"),
        command("Run all statements", RunAll, Editor, "secondary-shift-enter"),
        command("Explain statement", ExplainSql, Editor, "secondary-shift-e"),
        command("Format SQL", FormatSql, Editor, "secondary-shift-f"),
        // Ctrl on macOS too, where Cmd+Space is Spotlight.
        command("Show suggestions", ShowCompletions, Editor, "ctrl-space"),
        command("Begin transaction", BeginTransaction, Connection, ""),
        command("Commit transaction", CommitTransaction, Connection, ""),
        command("Roll back transaction", RollbackTransaction, Connection, ""),
        command("New query tab", NewTab, Connection, "secondary-t"),
        command("Close tab", CloseTab, Connection, "secondary-w"),
        command("Next tab", NextTab, Connection, "ctrl-tab"),
        command("Previous tab", PrevTab, Connection, "ctrl-shift-tab"),
        command("Go to connection, table or script", QuickOpen, Anywhere, "secondary-p"),
        command("Show commands", ShowCommands, Anywhere, "secondary-shift-p"),
        command("Copy selected cells", CopySelection, Results, "secondary-c"),
        command("Inspect row", PreviewCell, Results, "shift-enter"),
        command("Search results", SearchResults, Results, "secondary-f"),
        command("Compare results", CompareResults, Anywhere, ""),
        command("Follow foreign key", FollowReference, Results, "alt-enter"),
        command("Back to previous table", GoBack, Results, back),
        command("Forward to next table", GoForward, Results, forward),
        command("Show schema", ShowSchema, Connection, ""),
        command("Show history", ShowHistory, Connection, ""),
        command("Show scripts", ShowScripts, Connection, ""),
        command("Reload schema", ReloadSchema, Connection, ""),
        command("Show schema diagram", ShowDiagram, Connection, ""),
        command("Compare schemas", CompareSchemas, Anywhere, ""),
        command("Open another connection", NewConnection, Anywhere, ""),
        command("Close connection", CloseConnection, Connection, ""),
        command("Toggle Vim keys", ToggleVim, Anywhere, ""),
        command("Change theme", ChangeTheme, Anywhere, ""),
        command("Review agent proposals", ReviewProposals, Anywhere, ""),
        command("Open settings", OpenSettings, Anywhere, "secondary-,"),
    ]
}

/// Whether pressing `key` types text, which a shortcut on it would swallow.
pub fn types_text(key: &Keystroke) -> bool {
    let m = &key.modifiers;
    !(m.control || m.alt || m.platform || m.function) && (key.key.chars().count() == 1 || key.key == "space")
}

/// A key as `settings.toml` names it, e.g. `ctrl-shift-e`. GPUI takes any word for a
/// key, so a misspelt one would leave the command with a key nobody can press.
fn parse(text: &str, os: OperatingSystem) -> Option<Keystroke> {
    const NAMED: [&str; 16] = [
        "enter", "tab", "space", "backspace", "delete", "escape", "insert", "home", "end", "pageup", "pagedown", "left", "right", "up", "down", "menu",
    ];
    let key = Keystroke::parse_with_os(text, os).ok()?;
    let function = key.key.strip_prefix('f').and_then(|n| n.parse().ok()).is_some_and(|n: u8| (1..=35).contains(&n));
    let known = key.key.chars().count() == 1 || NAMED.contains(&key.key.as_str()) || function;
    (known && key.key_char.is_none() && !types_text(&key)).then_some(key)
}

/// A command with the key it has now.
pub struct Bound {
    pub command: Command,
    pub key: Option<Keystroke>,
    /// The user's key, or their removal of it, rather than the default.
    pub changed: bool,
}

/// Every command's key after `changes`. One that can't be read leaves the default.
pub fn bound(changes: &Changes, os: OperatingSystem) -> Vec<Bound> {
    commands(os)
        .into_iter()
        .map(|command| {
            let default = parse(command.default, os);
            let key = match changes.get(command.id()).map(String::as_str) {
                None => default.clone(),
                Some("") => None,
                Some(text) => parse(text, os).or_else(|| default.clone()),
            };
            Bound { changed: key != default, key, command }
        })
        .collect()
}

/// The entries of `changes` that do nothing, for the log.
fn unreadable(changes: &Changes, os: OperatingSystem) -> Vec<String> {
    let commands = commands(os);
    changes
        .iter()
        .filter_map(|(id, text)| match commands.iter().any(|c| c.id() == id) {
            false => Some(format!("ignored the shortcut for {id:?} in settings.toml: no such command")),
            true if text.is_empty() || parse(text, os).is_some() => None,
            true => Some(format!("ignored the shortcut {text:?} for {id} in settings.toml: not a usable key")),
        })
        .collect()
}

/// Gives a command a key, or none. Its default isn't kept as a change.
pub fn change(changes: &mut Changes, command: &Command, key: Option<&Keystroke>, os: OperatingSystem) {
    if key == parse(command.default, os).as_ref() {
        changes.remove(command.id());
    } else {
        changes.insert(command.id().into(), key.map(|k| k.unparse(os)).unwrap_or_default());
    }
}

/// What else the key of `all[ix]` does where that command works: another command, vim,
/// or the editor's and grid's own keys, unless a default already takes their place.
pub fn conflict(ix: usize, all: &[Bound], built_in: &[KeyBinding], vim: bool, os: OperatingSystem) -> Option<String> {
    let Bound { command, key: Some(key), .. } = &all[ix] else { return None };
    let shared = |other: &Command| [EDITOR, RESULTS, FIELD].iter().any(|(_, at)| command.reaches(at) && other.reaches(at));
    if let Some(other) = all.iter().enumerate().find(|(i, b)| *i != ix && b.key.as_ref() == Some(key) && shared(&b.command)) {
        return Some(format!("Also used by {}", other.1.command.label));
    }
    if vim && command.reaches(EDITOR.1) && crate::vim::takes(key) {
        return Some("Vim takes this key outside Insert mode".into());
    }
    let same = |b: &&KeyBinding| matches!(b.keystrokes(), [k] if (&k.inner().modifiers, &k.inner().key) == (&key.modifiers, &key.key));
    let same: Vec<&KeyBinding> = built_in.iter().filter(same).collect();
    [EDITOR, RESULTS, FIELD].iter().filter(|_| !same.is_empty()).find_map(|(place, at)| {
        let replaced = || all.iter().any(|b| b.command.reaches(at) && parse(b.command.default, os).as_ref() == Some(key));
        if !command.reaches(at) || replaced() {
            return None;
        }
        let other = same.iter().find(|b| reaches(b.predicate().as_deref(), at))?;
        Some(format!("Also used by {} {place}", words(other.action().name())))
    })
}

/// `input::SelectAll` as people say it: "Select all".
fn words(action: &str) -> String {
    let name = action.rsplit("::").next().unwrap_or(action);
    let mut words = String::new();
    for (i, c) in name.chars().enumerate() {
        if i > 0 && c.is_uppercase() {
            words.push(' ');
            words.extend(c.to_lowercase());
        } else {
            words.push(c);
        }
    }
    words
}

/// Whether a command is one `query` asks for, by name, place or key: every word of it.
pub fn matches(b: &Bound, query: &str) -> bool {
    let keys = b.key.as_ref().map(Kbd::format).unwrap_or_default();
    let text = format!("{} {} {keys}", b.command.label, b.command.place.label()).to_lowercase();
    query.to_lowercase().split_whitespace().all(|word| text.contains(word))
}

/// The keys in force. Observe it to redraw what names them.
pub struct Shortcuts {
    bound: Vec<Bound>,
    /// The keys the user can't change: GPUI Kit's, and the grid's arrows.
    pub built_in: Vec<KeyBinding>,
}

impl Global for Shortcuts {}

/// Binds every command's key, over all that's bound already.
pub fn init(changes: &Changes, cx: &mut App) {
    unreadable(changes, cx.platform_info().os).into_iter().for_each(crate::report);
    let built_in = cx.key_bindings().borrow().bindings().cloned().collect();
    cx.set_global(Shortcuts { bound: vec![], built_in });
    apply(changes, cx);
}

/// Puts `changes` in force. GPUI can't take back one binding, so all are made again.
pub fn apply(changes: &Changes, cx: &mut App) {
    let bound = bound(changes, cx.platform_info().os);
    let mut bindings = cx.global::<Shortcuts>().built_in.clone();
    for Bound { command, key, .. } in &bound {
        let Some(key) = key else { continue };
        let context = command.place.context().and_then(|c| KeyBindingContextPredicate::parse(c).ok()).map(Into::into);
        let keys = key.unparse(cx.platform_info().os);
        match KeyBinding::load(&keys, command.action.boxed_clone(), context, false, None, cx) {
            Ok(binding) => bindings.push(binding),
            Err(e) => crate::report(format!("couldn't bind {}: {e}", command.label)),
        }
    }
    cx.clear_key_bindings();
    cx.bind_keys(bindings);
    cx.global_mut::<Shortcuts>().bound = bound;
}

/// The key of `action` as this system writes it, if it has one.
pub fn text(action: &dyn Action, cx: &App) -> Option<String> {
    let bound = cx.global::<Shortcuts>().bound.iter().find(|b| b.command.action.partial_eq(action))?;
    bound.key.as_ref().map(Kbd::format)
}

/// A tooltip naming what a button does, and its key.
pub fn hint(does: &str, action: &dyn Action, cx: &App) -> String {
    match text(action, cx) {
        Some(keys) => format!("{does} ({keys})"),
        None => does.into(),
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: that brings in GPUI's own `test`.
    use super::{Bound, Changes, bound, change, conflict, matches, parse, types_text, unreadable, words};
    use gpui_kit::component::input::{Enter, Search, SelectAll};
    use gpui_kit::{Action as _, KeyBinding, Keystroke, OperatingSystem as Os};

    const SYSTEMS: [Os; 3] = [Os::Mac, Os::Linux, Os::Windows];

    fn changes(entries: &[(&str, &str)]) -> Changes {
        entries.iter().map(|(id, keys)| (id.to_string(), keys.to_string())).collect()
    }

    fn at(all: &[Bound], id: &str) -> usize {
        all.iter().position(|b| b.command.id() == id).unwrap()
    }

    fn keys(entries: &[(&str, &str)], id: &str, os: Os) -> Option<String> {
        let all = bound(&changes(entries), os);
        all[at(&all, id)].key.as_ref().map(|k| k.unparse(os))
    }

    fn clash(entries: &[(&str, &str)], id: &str, vim: bool) -> Option<String> {
        let built_in = [
            KeyBinding::new("ctrl-a", SelectAll, Some("Input")),
            KeyBinding::new("ctrl-f", Search, Some("Input")),
            KeyBinding::new("ctrl-enter", Enter { secondary: true, shift: false }, Some("Input")),
        ];
        let all = bound(&changes(entries), Os::Linux);
        conflict(at(&all, id), &all, &built_in, vim, Os::Linux)
    }

    #[test]
    fn defaults_can_be_read_and_dont_clash_on_any_system() {
        for os in SYSTEMS {
            let all = bound(&Changes::new(), os);
            for (ix, b) in all.iter().enumerate() {
                assert_eq!(b.key.is_some(), !b.command.default.is_empty(), "{}", b.command.label);
                assert!(!b.changed);
                assert_eq!(all.iter().filter(|o| o.command.id() == b.command.id()).count(), 1, "{}", b.command.id());
                assert_eq!(conflict(ix, &all, &[], true, os), None, "{}", b.command.label);
            }
        }
    }

    #[test]
    fn modifiers_follow_the_system() {
        for (os, new_tab, back, command) in
            [(Os::Mac, "cmd-t", "cmd-[", "cmd-j"), (Os::Linux, "ctrl-t", "alt-left", "super-j"), (Os::Windows, "ctrl-t", "alt-left", "win-j")]
        {
            assert_eq!(keys(&[], "NewTab", os).as_deref(), Some(new_tab));
            assert_eq!(keys(&[], "GoBack", os).as_deref(), Some(back));
            // The names of the Cmd, Super or Windows key are one key, whoever wrote the file.
            for name in ["cmd-j", "super-j", "win-j"] {
                assert_eq!(keys(&[("NewTab", name)], "NewTab", os).as_deref(), Some(command));
            }
            // Ctrl stays Ctrl on macOS, and what's saved reads back the same.
            for text in ["ctrl-j", "ctrl-alt-shift-f5", "ctrl--", "alt-pageup"] {
                assert_eq!(parse(&parse(text, os).unwrap().unparse(os), os), parse(text, os), "{text}");
            }
            assert_eq!(keys(&[("NewTab", "ctrl-j")], "NewTab", os).as_deref(), Some("ctrl-j"));
        }
    }

    #[test]
    fn a_shortcut_that_cant_be_read_leaves_the_default() {
        for bad in ["a", "shift-a", "space", "ctrl-", "ctrl-entre", "ctrl-k ctrl-s", "f99", "ctrl-a->b", "shift", "+++"] {
            assert_eq!(keys(&[("NewTab", bad)], "NewTab", Os::Linux).as_deref(), Some("ctrl-t"), "{bad}");
            assert_eq!(unreadable(&changes(&[("NewTab", bad)]), Os::Linux).len(), 1, "{bad}");
        }
        assert_eq!(unreadable(&changes(&[("Gone", "ctrl-j"), ("NewTab", ""), ("RunAll", "f5")]), Os::Linux).len(), 1);
        assert_eq!(keys(&[("NewTab", "")], "NewTab", Os::Linux), None);
    }

    #[test]
    fn changing_back_to_the_default_keeps_no_change() {
        let mut kept = Changes::new();
        let all = bound(&kept, Os::Linux);
        let command = &all[at(&all, "NewTab")].command;
        change(&mut kept, command, None, Os::Linux);
        assert_eq!(kept, changes(&[("NewTab", "")]));
        change(&mut kept, command, Some(&Keystroke::parse("ctrl-alt-n").unwrap()), Os::Linux);
        assert_eq!(kept, changes(&[("NewTab", "ctrl-alt-n")]));
        change(&mut kept, command, Some(&Keystroke::parse("ctrl-t").unwrap()), Os::Linux);
        assert_eq!(kept, Changes::new());
    }

    #[test]
    fn finds_what_else_a_key_does() {
        // Another command, seen from both, unless they never work in the same place.
        let taken = [("FormatSql", "ctrl-w")];
        assert_eq!(clash(&taken, "FormatSql", false).as_deref(), Some("Also used by Close tab"));
        assert_eq!(clash(&taken, "CloseTab", false).as_deref(), Some("Also used by Format SQL"));
        assert_eq!(clash(&[("FormatSql", "alt-enter")], "FormatSql", false), None);
        // The editor's own keys, but not from the grid.
        assert_eq!(clash(&[("NewTab", "ctrl-a")], "NewTab", false).as_deref(), Some("Also used by Select all in the SQL editor"));
        assert_eq!(clash(&[("SearchResults", "ctrl-a")], "SearchResults", false), None);
        assert_eq!(clash(&[("FormatSql", "ctrl-f")], "FormatSql", false).as_deref(), Some("Also used by Search in the SQL editor"));
        // Ctrl+Enter there is a command's already, so another may have it.
        assert_eq!(clash(&[("RunStatement", "f5"), ("RunAll", "ctrl-enter")], "RunAll", false), None);
        // Vim's, only while it's on and only where it is.
        assert_eq!(clash(&[("FormatSql", "ctrl-r")], "FormatSql", false), None);
        assert_eq!(clash(&[("FormatSql", "ctrl-r")], "FormatSql", true).as_deref(), Some("Vim takes this key outside Insert mode"));
        assert_eq!(clash(&[("GoBack", "ctrl-r")], "GoBack", true), None);
        assert_eq!(clash(&[("RunStatement", "f5")], "RunStatement", true), None);
    }

    #[test]
    fn search_covers_names_places_and_keys() {
        let all = bound(&Changes::new(), Os::Linux);
        let found = |query: &str| all.iter().filter(|b| matches(b, query)).map(|b| b.command.id()).collect::<Vec<_>>();
        assert_eq!(found("format editor"), ["FormatSql"]);
        assert_eq!(found("CLOSE tab"), ["CloseTab"]);
        assert_eq!(found("").len(), all.len());
        if !cfg!(target_os = "macos") {
            assert_eq!(found("ctrl+shift+e results"), Vec::<&str>::new());
            assert!(found("ctrl+shift+e").contains(&"ExplainSql"));
        }
    }

    #[test]
    fn typing_and_names() {
        let types = |text: &'static str| types_text(&Keystroke::parse(text).unwrap());
        assert!(types("a") && types("shift-a") && types("space"));
        assert!(!types("ctrl-a") && !types("f5") && !types("shift-enter"));
        assert_eq!(words(SelectAll.name()), "Select all");
    }
}
