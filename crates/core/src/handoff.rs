//! SQL an AI agent hands to the person through the MCP server, to review and
//! run. Nothing here runs it.
//!
//! The MCP server and the app are separate processes. The server drops a note
//! in an inbox folder; the app, checking every second, makes it a proposal
//! ([`crate::proposals`]). A note sent while the app is closed waits there.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::access::Access;
use crate::connections::Connection;
use crate::private;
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

/// Whether SQL meant for `database` can go to a connection as it's open now.
/// A closed connection can only open its default database.
pub fn matches_database(database: Option<&str>, current: Option<&Open>) -> bool {
    database == current.and_then(|o| o.database.as_deref())
}

/// SQL waiting for the app.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Note {
    /// Saved connection id.
    pub connection: String,
    /// Database override at the time the agent chose its target.
    pub database: Option<String>,
    /// SQL with its attribution: all an app from before proposals reads.
    pub text: String,
    /// `None` from a server that predates proposals.
    #[serde(default)]
    pub proposal: Option<Proposed>,
}

/// What the person is asked to approve.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Proposed {
    /// Who sent it, as the client named itself.
    pub client: String,
    pub title: Option<String>,
    /// The SQL alone, exactly as it would run.
    pub sql: String,
    /// The connection as it was, to notice if it's since been edited to point
    /// elsewhere: its id stays the same. Passwords aren't part of it.
    pub target: Connection,
    /// Seconds since the Unix epoch.
    pub at: u64,
}

/// Queues SQL for the app. A separate extension keeps older apps from
/// interpreting a database-specific note as an unrestricted one.
///
/// # Errors
/// Returns an error if the note cannot be written or published.
pub fn send(inbox: &Path, note: &Note) -> Result<(), String> {
    std::fs::create_dir_all(inbox).map_err(|e| e.to_string())?;
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let path = inbox.join(format!("{nanos}-{}.sql-note", std::process::id()));
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec(note).map_err(|e| e.to_string())?;
    private::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(tmp, path).map_err(|e| e.to_string())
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
/// and the server right after starting it, so a call that follows doesn't
/// start a second app.
pub fn mark_alive(inbox: &Path) {
    let _ = std::fs::create_dir_all(inbox).and_then(|()| std::fs::write(inbox.join(ALIVE), ""));
}

/// Reads pending SQL oldest first. The app deletes each file once it has kept
/// the proposal.
pub fn pending(inbox: &Path) -> Vec<(PathBuf, Note)> {
    mark_alive(inbox);
    let Ok(entries) = std::fs::read_dir(inbox) else { return vec![] };
    let mut notes: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| is_note(p)).collect();
    notes.sort();
    notes.into_iter().filter_map(|path| {
        // From a server that let everyone read them.
        if let Err(e) = private::restrict(&path) {
            eprintln!("couldn't make SQL an agent sent private: {e}");
        }
        let contents = std::fs::read_to_string(&path).ok()?;
        let note = if path.extension()?.to_str()? == "note" {
            let (id, text) = contents.split_once('\n')?;
            Note { connection: id.into(), database: None, text: text.into(), proposal: None }
        } else {
            serde_json::from_str(&contents).ok()?
        };
        Some((path, note))
    }).collect()
}

fn is_note(path: &Path) -> bool {
    matches!(path.extension().and_then(|x| x.to_str()), Some("note" | "sql-note"))
}

/// How many notes wait for the app, readable or not.
pub(crate) fn queued(inbox: &Path) -> usize {
    std::fs::read_dir(inbox).map_or(0, |entries| entries.filter_map(Result::ok).filter(|e| is_note(&e.path())).count())
}

/// What the app does with a note, by what the files say now.
#[derive(Debug, PartialEq)]
pub enum Delivery<'a> {
    /// Make it a proposal for this connection.
    Deliver(&'a Connection),
    /// Agents lost the connection since they sent it: this one, or `None` if
    /// it was deleted.
    Discard(Option<&'a Connection>),
    /// Nobody can tell whether it's allowed: leave it for the next check.
    Keep,
}

/// Decides on a note for `connection`, given what [`crate::access::saved`]
/// says. Whether its workspace is still open on what it pointed to before
/// matters later: when the person approves the proposal or opens it.
pub fn delivery<'a>(connection: &str, saved: &'a Result<Vec<(Connection, Access)>, String>) -> Delivery<'a> {
    let Ok(saved) = saved else { return Delivery::Keep };
    match saved.iter().find(|(c, _)| c.id == connection) {
        Some((c, access)) if *access > Access::Disabled => Delivery::Deliver(c),
        found => Delivery::Discard(found.map(|(c, _)| c)),
    }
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
    private::write(&tmp, json.as_bytes()).map_err(|e| e.to_string())?;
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
    fn notes_from_any_version_arrive_and_scripts_grow() {
        let root = std::env::temp_dir().join(format!("yadbc-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (inbox, dir) = (root.join("inbox"), root.join("scripts"));
        assert!(!app_running(&inbox));
        mark_alive(&inbox);
        assert!(app_running(&inbox), "a server that just started the app sees it running");
        std::fs::write(inbox.join("0.note"), "c1\n-- a\nselect 1\n").unwrap();
        std::fs::write(inbox.join("1.sql-note"), r#"{"connection":"c2","database":null,"text":"select 2"}"#).unwrap();
        let target = Connection::new("shop".into(), crate::connections::Kind::Sqlite { path: "/shop.db".into() });
        let proposal = Proposed { client: "Codex".into(), title: None, sql: "select 3".into(), target, at: 1 };
        let sent = Note { connection: "c3".into(), database: Some("archive".into()), text: "-- b\nselect 3\n".into(), proposal: Some(proposal) };
        send(&inbox, &sent).unwrap();
        let notes: Vec<Note> = pending(&inbox).into_iter().map(|(_, note)| note).collect();
        let older = |id: &str, text: &str| Note { connection: id.into(), database: None, text: text.into(), proposal: None };
        assert_eq!(notes, [older("c1", "-- a\nselect 1\n"), older("c2", "select 2"), sent]);
        assert!(app_running(&inbox));
        // No scripts yet: a new one; then the same one grows.
        let first = append_to_latest(&dir, "-- a\nselect 1\n").unwrap();
        assert_eq!(append_to_latest(&dir, "-- b\nselect 2\n").unwrap(), first);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "-- a\nselect 1\n\n-- b\nselect 2\n");
        assert_eq!(scripts::open_tabs(&dir), [first]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_the_inbox_old_notes_too() {
        let inbox = std::env::temp_dir().join(format!("yadbc-inbox-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&inbox);
        let note = Note { connection: "c".into(), database: None, text: "select 1".into(), proposal: None };
        send(&inbox, &note).unwrap();
        publish_open(&inbox, &[]).unwrap();
        private::assert_private(&inbox.join(OPEN));
        let sent = pending(&inbox).remove(0).0;
        private::assert_private(&sent);
        private::expose(&sent);
        assert_eq!(pending(&inbox).len(), 1);
        private::assert_private(&sent);
        let _ = std::fs::remove_dir_all(&inbox);
    }

    #[test]
    fn notes_reach_only_connections_agents_still_have() {
        let conn = |id: &str| Connection { id: id.into(), ..Connection::new(id.into(), crate::connections::Kind::Sqlite { path: "/x.db".into() }) };
        let saved = Ok(vec![(conn("open"), Access::Scratchpad), (conn("closed"), Access::Disabled)]);
        assert_eq!(delivery("open", &saved), Delivery::Deliver(&conn("open")));
        assert_eq!(delivery("closed", &saved), Delivery::Discard(Some(&conn("closed"))));
        assert_eq!(delivery("deleted", &saved), Delivery::Discard(None));
        assert_eq!(delivery("open", &Err("no such file".into())), Delivery::Keep);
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
