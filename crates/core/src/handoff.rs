//! SQL an AI agent hands to the person through the MCP server: appended to
//! the connection's scratchpad for them to read and run. Nothing here runs it.
//!
//! The MCP server and the app are separate processes. While the app runs, the
//! server drops a note in an inbox folder, and the app (checking every second)
//! appends the SQL to the open tab, which holds the latest text. Otherwise the
//! server appends to the connection's latest script itself, and it opens when
//! the person connects.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::access::Access;
use crate::connections::Connection;
use crate::scripts;

/// `~/.local/share/yadbc/inbox` on Linux.
pub fn inbox() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("inbox")
}

/// The file the running app touches on each check.
const ALIVE: &str = ".alive";

/// The file where the running app lists its open connections.
const OPEN: &str = ".open.json";

/// A connection open in the app, as the MCP server sees it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Open {
    /// The saved connection's id.
    pub id: String,
    /// The database switched to in the app; `None` for the connection's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// The one showing.
    #[serde(default)]
    pub active: bool,
    /// The [`Connection::fingerprint`] it was opened with; `None` from an app
    /// older than this. The list lags an edit by up to a second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

impl Open {
    /// Whether this is an entry for `conn` from before it pointed elsewhere.
    pub fn outdated(&self, conn: &Connection) -> bool {
        self.id == conn.id && self.target.as_ref().is_some_and(|t| *t != conn.fingerprint())
    }
}

/// The app counts as running if it checked the inbox this recently.
const ALIVE_FOR: Duration = Duration::from_secs(5);

/// The text to append: `sql` under a comment saying who wrote it and why.
pub fn entry(client: &str, title: Option<&str>, sql: &str) -> String {
    let title = title.map(str::trim).filter(|t| !t.is_empty());
    let about = title.map_or(String::new(), |t| format!(": {}", t.split_whitespace().collect::<Vec<_>>().join(" ")));
    format!("-- {client}{about}\n{}\n", sql.trim())
}

/// `text` after `existing`, a blank line between them.
pub fn append_to(existing: &str, text: &str) -> String {
    let existing = existing.trim_end();
    if existing.is_empty() { text.to_string() } else { format!("{existing}\n\n{text}") }
}

/// A closed connection can only open its default database. A switched
/// database must be open before its scratchpad can receive SQL.
pub fn matches_database(database: Option<&str>, current: Option<&Open>) -> bool {
    database == current.and_then(|o| o.database.as_deref())
}

/// A scratchpad entry waiting for its target database.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Note {
    /// Saved connection id.
    pub connection: String,
    /// Database override at the time the agent chose its target.
    pub database: Option<String>,
    /// SQL with its attribution.
    pub text: String,
}

/// Queues SQL for the app. A separate extension keeps older apps from
/// interpreting a database-specific note as an unrestricted one.
///
/// # Errors
/// Returns an error if the note cannot be written or published.
pub fn send(inbox: &Path, connection: &str, database: Option<&str>, text: &str) -> Result<(), String> {
    std::fs::create_dir_all(inbox).map_err(|e| e.to_string())?;
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let note = inbox.join(format!("{nanos}-{}.sql-note", std::process::id()));
    let tmp = note.with_extension("tmp");
    let entry = Note { connection: connection.into(), database: database.map(str::to_owned), text: text.into() };
    let bytes = serde_json::to_vec(&entry).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(tmp, note).map_err(|e| e.to_string())
}

/// Appends `text` to the latest script in `dir` (a new one if there's none),
/// and makes sure it opens with the connection. Returns the script's path.
pub fn append_to_latest(dir: &Path, text: &str) -> Result<PathBuf, String> {
    let latest = scripts::list(dir).map_err(|e| e.to_string())?.into_iter().next().map(|s| s.path);
    let path = match latest {
        Some(path) => path,
        None => scripts::create(dir).map_err(|e| e.to_string())?,
    };
    let existing = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    std::fs::write(&path, append_to(&existing, text)).map_err(|e| e.to_string())?;
    let mut open = scripts::open_tabs(dir);
    if !open.contains(&path) {
        open.push(path.clone());
        scripts::set_open_tabs(dir, &open).map_err(|e| e.to_string())?;
    }
    Ok(path)
}

/// Marks the app as running for the next few seconds: the app on each check,
/// and the server right after starting it, so a call that follows sends its
/// SQL to the inbox instead of starting a second app.
pub fn mark_alive(inbox: &Path) {
    let _ = std::fs::create_dir_all(inbox).and_then(|()| std::fs::write(inbox.join(ALIVE), ""));
}

/// Reads pending SQL oldest first. The app claims each file only after
/// checking the live workspace, since a switch can finish during this read.
pub fn pending(inbox: &Path) -> Vec<(PathBuf, Note)> {
    mark_alive(inbox);
    let Ok(entries) = std::fs::read_dir(inbox) else { return vec![] };
    let mut notes: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path())
        .filter(|p| matches!(p.extension().and_then(|x| x.to_str()), Some("note" | "sql-note")))
        .collect();
    notes.sort();
    notes.into_iter().filter_map(|path| {
        let contents = std::fs::read_to_string(&path).ok()?;
        let note = if path.extension()?.to_str()? == "note" {
            let (id, text) = contents.split_once('\n')?;
            Note { connection: id.into(), database: None, text: text.into() }
        } else {
            serde_json::from_str(&contents).ok()?
        };
        Some((path, note))
    }).collect()
}

/// What the app does with a note, by what the files say now.
#[derive(Debug, PartialEq)]
pub enum Delivery<'a> {
    /// Add it to this connection's scratchpad.
    Deliver(&'a Connection),
    /// Agents lost the connection since they sent it: this one, or `None` if
    /// it was deleted.
    Discard(Option<&'a Connection>),
    /// Leave it for the next check: nobody can tell whether it's allowed, or
    /// this connection is still open on what it pointed to before. Its scripts
    /// are that workspace's too, so the SQL could end up run there.
    Keep(Option<&'a Connection>),
}

/// Decides on a note for `connection`, given what [`crate::access::saved`]
/// says and, if it's open, the connection its workspace was opened from.
pub fn delivery<'a>(connection: &str, saved: &'a Result<Vec<(Connection, Access)>, String>, opened: Option<&Connection>) -> Delivery<'a> {
    let Ok(saved) = saved else { return Delivery::Keep(None) };
    match saved.iter().find(|(c, _)| c.id == connection) {
        Some((c, access)) if *access > Access::Disabled => match opened {
            Some(opened) if !opened.same_target(c) => Delivery::Keep(Some(c)),
            _ => Delivery::Deliver(c),
        },
        found => Delivery::Discard(found.map(|(c, _)| c)),
    }
}

/// Only one app can claim a note, and only while its target matches.
pub fn claim(path: &Path, note: &Note, open: &[Open]) -> bool {
    let current = open.iter().find(|o| o.id == note.connection);
    matches_database(note.database.as_deref(), current) && std::fs::remove_file(path).is_ok()
}

/// Lists the app's open connections for the MCP server. Written whole, then
/// renamed, so the server never reads half of it.
///
/// # Errors
/// Returns an error if the list cannot be serialized, written or renamed.
pub fn publish_open(inbox: &Path, open: &[Open]) -> Result<(), String> {
    std::fs::create_dir_all(inbox).map_err(|e| e.to_string())?;
    let json = serde_json::to_string(open).map_err(|e| e.to_string())?;
    let tmp = inbox.join(format!("{OPEN}.{}", std::process::id()));
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, inbox.join(OPEN)).map_err(|e| e.to_string())
}

/// The connections open in the app: none when it isn't running, whatever
/// it last wrote.
pub fn open_in_app(inbox: &Path) -> Vec<Open> {
    if !app_running(inbox) {
        return vec![];
    }
    std::fs::read_to_string(inbox.join(OPEN)).ok().and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default()
}

/// Whether the app checked the inbox in the last few seconds.
pub fn app_running(inbox: &Path) -> bool {
    std::fs::metadata(inbox.join(ALIVE))
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < ALIVE_FOR))
}

/// How to start the app, and so how a client starts its MCP server (with
/// `mcp` after it): the AppImage when running from one, since the path it
/// runs from changes each time; else this program, or `yadbc` beside it.
pub fn app_program() -> Option<PathBuf> {
    if let Some(appimage) = std::env::var_os("APPIMAGE") {
        return Some(appimage.into());
    }
    let exe = std::env::current_exe().ok()?;
    if exe.file_stem().is_some_and(|s| s == "yadbc") {
        return Some(exe);
    }
    let app = exe.with_file_name(if cfg!(windows) { "yadbc.exe" } else { "yadbc" });
    app.is_file().then_some(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_append_under_a_comment() {
        assert_eq!(entry("Claude Code", Some(" Top\ncustomers "), " select 1; "), "-- Claude Code: Top customers\nselect 1;\n");
        assert_eq!(entry("Codex", None, "select 1"), "-- Codex\nselect 1\n");
        assert_eq!(append_to("select 0;\n\n\n", "-- x\n"), "select 0;\n\n-- x\n");
        assert_eq!(append_to("  \n", "-- x\n"), "-- x\n");
    }

    #[test]
    fn sent_sql_reaches_the_app_once_or_the_latest_script() {
        let root = std::env::temp_dir().join(format!("yadbc-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (inbox, dir) = (root.join("inbox"), root.join("scripts"));
        assert!(!app_running(&inbox));
        mark_alive(&inbox);
        assert!(app_running(&inbox), "a server that just started the app sees it running");
        std::fs::write(inbox.join("0.note"), "c1\n-- a\nselect 1\n").unwrap();
        send(&inbox, "c2", Some("archive"), "-- b\nselect 2\n").unwrap();
        let notes = pending(&inbox);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].1.connection, "c1");
        assert_eq!(notes[0].1.text, "-- a\nselect 1\n");
        assert_eq!(notes[0].1.database, None);
        let note = &notes[1].1;
        assert_eq!(note.connection, "c2");
        assert_eq!(note.text, "-- b\nselect 2\n");
        assert_eq!(note.database.as_deref(), Some("archive"));
        assert!(claim(&notes[0].0, &notes[0].1, &[]));
        let path = &notes[1].0;
        assert!(!claim(path, note, &[]));
        let mut open = [Open { id: "c2".into(), database: None, active: true, target: None }];
        assert!(!claim(path, note, &open));
        open[0].database = Some("archive".into());
        assert!(claim(path, note, &open));
        assert!(!claim(path, note, &open));
        assert!(pending(&inbox).is_empty());
        assert!(app_running(&inbox));
        // No scripts yet: a new one; then the same one grows.
        let first = append_to_latest(&dir, "-- a\nselect 1\n").unwrap();
        assert_eq!(append_to_latest(&dir, "-- b\nselect 2\n").unwrap(), first);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "-- a\nselect 1\n\n-- b\nselect 2\n");
        assert_eq!(scripts::open_tabs(&dir), [first]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn notes_reach_only_connections_agents_still_have() {
        let conn = |id: &str| Connection { id: id.into(), ..Connection::new(id.into(), crate::connections::Kind::Sqlite { path: "/x.db".into() }) };
        let saved = Ok(vec![(conn("open"), Access::Scratchpad), (conn("closed"), Access::Disabled)]);
        assert_eq!(delivery("open", &saved, None), Delivery::Deliver(&conn("open")));
        assert_eq!(delivery("closed", &saved, None), Delivery::Discard(Some(&conn("closed"))));
        assert_eq!(delivery("deleted", &saved, None), Delivery::Discard(None));
        assert_eq!(delivery("open", &Err("no such file".into()), None), Delivery::Keep(None));
        // Open: delivered there, unless the saved one points elsewhere since.
        let renamed = Connection { name: "x".into(), ..conn("open") };
        assert_eq!(delivery("open", &saved, Some(&renamed)), Delivery::Deliver(&conn("open")));
        let before = |id| Connection { kind: crate::connections::Kind::Sqlite { path: "/prod.db".into() }, ..conn(id) };
        assert_eq!(delivery("open", &saved, Some(&before("open"))), Delivery::Keep(Some(&conn("open"))));
        // Nor to a tab that would run it without the question it should ask now.
        let asks = Connection { confirm: crate::connections::Confirm::Writes, ..conn("open") };
        assert_eq!(delivery("open", &Ok(vec![(asks.clone(), Access::Scratchpad)]), Some(&conn("open"))), Delivery::Keep(Some(&asks)));
        assert_eq!(delivery("closed", &saved, Some(&before("closed"))), Delivery::Discard(Some(&conn("closed"))));
    }

    #[test]
    fn scratchpad_waits_for_the_pinned_database() {
        let current = Open { id: "c".into(), database: Some("archive".into()), active: false, target: None };
        assert!(matches_database(Some("archive"), Some(&current)));
        assert!(!matches_database(Some("other"), Some(&current)));
        assert!(!matches_database(None, Some(&current)));
        assert!(!matches_database(Some("archive"), None));
        assert!(matches_database(None, None));
    }

    #[test]
    fn open_connections_show_only_while_the_app_runs() {
        let inbox = std::env::temp_dir().join(format!("yadbc-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&inbox);
        let open = [
            Open { id: "billing".into(), database: None, active: false, target: None },
            Open { id: "orders".into(), database: Some("analytics".into()), active: true, target: Some("t".into()) },
        ];
        publish_open(&inbox, &open).unwrap();
        assert_eq!(open_in_app(&inbox), [], "not running: nothing open");
        mark_alive(&inbox);
        assert_eq!(open_in_app(&inbox), open);
        publish_open(&inbox, &[]).unwrap();
        assert_eq!(open_in_app(&inbox), []);
        let _ = std::fs::remove_dir_all(&inbox);
    }
}
