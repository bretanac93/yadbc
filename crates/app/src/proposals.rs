//! Deciding on SQL that agents proposed: whether an approval holds, and what
//! became of the run. No GPUI here.
//!
//! An approval is the person running the SQL, so it needs less than an agent
//! running it would: any access except Disabled will do. Scratchpad only is the
//! level that sends everything here, and a read-only connection refuses writes
//! by itself. Disabled means no SQL from agents at all, so it refuses even what
//! was proposed before.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use yadbc_core::access::{self, Access};
use yadbc_core::activity::{self, Entry, Outcome, REVIEW};
use yadbc_core::connections::Connection;
use yadbc_core::handoff::{self, Note};
use yadbc_core::proposals::{Proposal, Proposals, State};
use yadbc_core::{Dialect, Session, history};
use yadbc_sql::redact;

/// Where a proposal would run: a workspace's own connection, which an edit to
/// the saved one doesn't change, and how it's open.
#[derive(Clone)]
pub struct Place {
    pub connection: Connection,
    pub open: handoff::Open,
}

/// A saved connection and what agents may do there, as [`access::current`] reads them.
pub type Saved = Result<Option<(Connection, Access)>, String>;

/// Why SQL can't be taken from `p`, to run or to edit; None if it can.
fn closed(p: &Proposal, saved: &Saved, place: Option<&Place>) -> Option<String> {
    match saved {
        Err(_) => Some("The saved connections couldn't be read, so nothing was done. Try again.".into()),
        Ok(None) => Some(format!("{} was deleted.", p.name())),
        Ok(Some((_, Access::Disabled))) => Some(format!("Agents are disabled on {}.", p.name())),
        // The id is the same, but the workspace is still on what it was opened from.
        Ok(Some((now, _))) if place.is_some_and(|at| !at.connection.same_target(now)) => {
            Some(format!("{} is open with its earlier settings. Close it and connect again first.", p.name()))
        }
        Ok(Some(_)) => None,
    }
}

/// Why approving `p` can't run it; None if it can. `place` is its connection's
/// open workspace.
pub fn refusal(p: &Proposal, saved: &Saved, place: Option<&Place>) -> Option<String> {
    if let Some(why) = closed(p, saved, place) {
        return Some(why);
    }
    // The person runs it, so what agents may do only has to be something.
    let target = p.target.as_ref().filter(|t| access::recheck(t, Access::ReadWrite, saved).is_some());
    let Some(target) = target else {
        return Some(format!("{} has changed since this was proposed. Open the SQL in the editor to check it.", p.name()));
    };
    if place.is_none() {
        return Some(format!("Connect to {} first.", p.name()));
    }
    wrong_database(p, place).or_else(|| unclear(&p.sql, target.kind.dialect()))
}

/// Why opening `p` in the editor can't work; None if it can. With no place, it
/// goes to the connection's script, which opens on its own database.
pub fn open_refusal(p: &Proposal, saved: &Saved, place: Option<&Place>) -> Option<String> {
    closed(p, saved, place).or_else(|| wrong_database(p, place))
}

fn wrong_database(p: &Proposal, place: Option<&Place>) -> Option<String> {
    if handoff::matches_database(p.database.as_deref(), place.map(|p| &p.open)) {
        return None;
    }
    Some(match &p.database {
        Some(d) => format!("This is for the database {d}. Switch {} to it first.", p.name()),
        None => format!("This is for the database {} connects to. Switch back to it first.", p.name()),
    })
}

/// Why what's shown might not be what runs.
fn unclear(sql: &str, dialect: Dialect) -> Option<String> {
    if !yadbc_sql::parameters(sql, dialect).is_empty() {
        return Some("This has :name parameters. Open it in the editor to give them values.".into());
    }
    // Right-to-left overrides reorder what's shown; other controls don't show at all.
    let hides = |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') || (c.is_control() && !matches!(c, '\n' | '\t'));
    sql.contains(hides).then(|| "This has invisible characters that can hide what it does. Ask for it again without them.".into())
}

fn redacted(p: &Proposal, error: &str) -> String {
    redact::error(error, &p.sql, p.target.as_ref().map_or(Dialect::POSTGRES, |c| c.kind.dialect()))
}

/// The proposals, and the activity log that says what happened to each.
pub struct Desk {
    store: Proposals,
    log: PathBuf,
}

impl Desk {
    pub fn open(store: &Path, log: PathBuf) -> Result<Desk, String> {
        let store = Proposals::open(store).map_err(|e| e.to_string())?;
        store.interrupt_unfinished().map_err(|e| e.to_string())?;
        Ok(Desk { store, log })
    }

    pub fn list(&self) -> Result<Vec<Proposal>, String> {
        self.store.list().map_err(|e| e.to_string())
    }

    /// Keeps the proposal in `note` and deletes the file; true if it's new. On
    /// an error the file stays, to try again.
    pub fn receive(&self, file: &Path, note: &Note) -> Result<bool, String> {
        let key = file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        let new = self.store.add(&key, note).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(file);
        Ok(new)
    }

    /// Notes SQL that was never shown, without naming its connection.
    pub fn discarded(&self, note: &Note) {
        self.write(Entry {
            client: note.proposal.as_ref().map_or("Unknown client", |p| &p.client).into(),
            tool: REVIEW.into(),
            connection: None,
            database: None,
            outcome: Outcome::Refused,
            sql: None,
            error: Some("Agents can't use the connection any more; the SQL was discarded.".into()),
        });
    }

    /// Declines `p`, or notes that it was taken to the editor; false if it was
    /// already decided. Taking an old one to the editor again changes nothing.
    pub fn decide(&self, p: &Proposal, state: State) -> Result<bool, String> {
        let decided = self.store.advance(p.id, state, None).map_err(|e| e.to_string())?;
        if decided {
            self.note(p, state, None);
        }
        Ok(decided)
    }

    fn settle(&self, p: &Proposal, state: State, detail: Option<&str>) {
        match self.store.advance(p.id, state, detail) {
            Ok(true) => self.note(p, state, detail),
            Ok(false) => {}
            Err(e) => crate::report(format!("couldn't note what became of a proposal: {e}")),
        }
    }

    fn note(&self, p: &Proposal, state: State, detail: Option<&str>) {
        let outcome = match state {
            State::Pending => Outcome::Proposed,
            State::Approved => Outcome::Approved,
            State::Succeeded => Outcome::Succeeded,
            State::Failed => Outcome::Failed,
            State::Canceled => Outcome::Canceled,
            State::Interrupted => Outcome::Interrupted,
            State::Declined => Outcome::Declined,
            State::Opened => Outcome::Opened,
        };
        self.log(p, outcome, detail);
    }

    /// Not its title: that's the agent's own words, so there's no telling what to
    /// leave out of it.
    fn log(&self, p: &Proposal, outcome: Outcome, detail: Option<&str>) {
        self.write(Entry {
            client: p.client.clone(),
            tool: REVIEW.into(),
            connection: p.target.as_ref().map(|c| c.name.clone()),
            database: p.database.clone(),
            outcome,
            sql: p.target.as_ref().map(|c| redact::sql(&p.sql, c.kind.dialect()).chars().take(300).collect()),
            error: detail.map(Into::into),
        });
    }

    fn write(&self, entry: Entry) {
        if let Err(e) = activity::append(&self.log, history::now(), &entry) {
            eprintln!("couldn't write the activity log: {e}");
        }
    }
}

/// Approves `p` if it still may run where the person saw it would, reading the
/// connections and settings again. `session` is the tab's own connection, made
/// first: nothing is approved when that fails, and access can't change while it
/// connects. Blocking: call off the UI thread.
///
/// On `Ok`, the caller must run it: this is the only time it can.
pub fn approve(desk: &Arc<Desk>, p: &Proposal, connections: &Path, settings: &Path, place: Option<&Place>, session: Result<Session, String>) -> Result<(Session, Approved), String> {
    let saved = access::current(connections, settings, &p.connection);
    let refused = refusal(p, &saved, place);
    let checked = match (refused, session) {
        (Some(why), _) => Err(why),
        (None, Err(e)) => Err(format!("Couldn't connect, so nothing ran: {e}")),
        (None, Ok(session)) => Ok(session),
    };
    let session = checked.inspect_err(|why| {
        // The log doesn't name a connection that agents can't use.
        let hidden = !matches!(&saved, Ok(Some((_, access))) if *access > Access::Disabled);
        match hidden {
            true => desk.log(&Proposal { target: None, database: None, ..p.clone() }, Outcome::Refused, Some("Agents can't use the connection any more.")),
            false => desk.log(p, Outcome::Refused, Some(&redacted(p, why))),
        }
    })?;
    match desk.store.advance(p.id, State::Approved, None) {
        Ok(true) => {
            desk.note(p, State::Approved, None);
            Ok((session, Approved { desk: desk.clone(), proposal: p.clone(), started: false, ended: false }))
        }
        Ok(false) => Err("This was already decided, so nothing ran.".into()),
        Err(e) => Err(format!("The approval couldn't be saved, so nothing ran: {e}")),
    }
}

/// The right to run a proposal, once. Dropping it notes that it never ran, or
/// that its result is unknown.
pub struct Approved {
    desk: Arc<Desk>,
    proposal: Proposal,
    started: bool,
    ended: bool,
}

impl Approved {
    pub fn sql(&self) -> &str {
        &self.proposal.sql
    }

    /// Whether a run about to start is the approved one: the same SQL, the
    /// first time. Edited SQL is the person's own.
    pub fn starts(&mut self, sql: &str) -> bool {
        let first = !std::mem::replace(&mut self.started, true);
        if first && sql != self.proposal.sql {
            self.started = false;
        }
        first && self.started
    }

    /// The run ended: with an error, canceled (no rows), or done.
    pub fn end(mut self, rows: Option<u64>, error: Option<&str>) {
        self.ended = true;
        let error = error.map(|e| redacted(&self.proposal, e));
        let state = match (&error, rows) {
            (Some(_), _) => State::Failed,
            (None, None) => State::Canceled,
            (None, Some(_)) => State::Succeeded,
        };
        self.desk.settle(&self.proposal, state, error.as_deref());
    }
}

impl Drop for Approved {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let (state, why) = match self.started {
            true => (State::Interrupted, "Its tab closed before the result came. It may have run."),
            false => (State::Canceled, "It didn't run."),
        };
        self.desk.settle(&self.proposal, state, Some(why));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yadbc_core::Sqlite;
    use yadbc_core::connections::Kind;

    fn shop() -> Connection {
        Connection { id: "c1".into(), ..Connection::new("shop".into(), Kind::Sqlite { path: "/shop.db".into() }) }
    }

    fn proposal(sql: &str) -> Proposal {
        Proposal {
            id: 1,
            client: "Codex".into(),
            title: None,
            sql: sql.into(),
            connection: "c1".into(),
            database: None,
            target: Some(shop()),
            proposed_at: 0,
            state: State::Pending,
            decided_at: None,
            detail: None,
        }
    }

    fn place(connection: Connection, database: Option<&str>) -> Place {
        let open = handoff::Open { id: connection.id.clone(), database: database.map(Into::into), active: true };
        Place { connection, open }
    }

    #[test]
    fn a_stale_proposal_is_refused() {
        let p = proposal("select 1");
        let here = place(shop(), None);
        let ok = |access| Ok(Some((shop(), access)));
        for access in [Access::Scratchpad, Access::ReadOnly, Access::ReadWrite] {
            assert_eq!(refusal(&p, &ok(access), Some(&here)), None, "{access:?}");
        }
        let moved = Connection { kind: Kind::Sqlite { path: "/prod.db".into() }, ..shop() };
        let writable = Access::ReadWrite;
        let refused = |saved: Saved, place: Option<&Place>, why: &str| {
            let got = refusal(&p, &saved, place).unwrap_or_default();
            assert!(got.contains(why), "{got:?} should say {why:?}");
        };
        refused(ok(Access::Disabled), Some(&here), "disabled");
        refused(Ok(None), Some(&here), "deleted");
        refused(Err("line 3: password = …".into()), Some(&here), "couldn't be read");
        refused(Ok(Some((moved.clone(), writable))), None, "has changed");
        refused(ok(writable), Some(&place(Connection { read_only: true, ..shop() }, None)), "earlier settings");
        // Edited to point elsewhere, with the same id: this workspace is still on the old server.
        refused(Ok(Some((moved.clone(), writable))), Some(&here), "earlier settings");
        refused(ok(writable), Some(&place(moved.clone(), None)), "earlier settings");
        // Edited, and open again on the new settings: still not where it was proposed for.
        refused(Ok(Some((moved.clone(), writable))), Some(&place(moved, None)), "has changed");
        refused(ok(writable), None, "Connect to “shop”");
        refused(ok(writable), Some(&place(shop(), Some("archive"))), "Switch back");
        let archive = Proposal { database: Some("archive".into()), ..p.clone() };
        assert!(refusal(&archive, &ok(writable), Some(&here)).unwrap().contains("the database archive"));
        assert_eq!(refusal(&archive, &ok(writable), Some(&place(shop(), Some("archive")))), None);
        // Renamed, regrouped or given other access: the same place.
        let filed = Connection { name: "Shop".into(), group: Some("g".into()), agents: Some(Access::Scratchpad), ..shop() };
        assert_eq!(refusal(&p, &Ok(Some((filed, writable))), Some(&here)), None);
        // An older server's note doesn't say what it was for.
        assert!(refusal(&Proposal { target: None, ..p }, &ok(writable), Some(&here)).is_some());
    }

    #[test]
    fn only_sql_that_runs_as_shown_can_be_approved() {
        let run = |sql: &str| refusal(&proposal(sql), &Ok(Some((shop(), Access::ReadOnly))), Some(&place(shop(), None)));
        assert_eq!(run("select 'é ✓ :no', x\n\tfrom t"), None);
        assert!(run("delete from t where id = :id").unwrap().contains(":name"));
        for sql in ["select 1 \u{202e}--", "select 1\u{0} ", "select 1\r--x", "select '\u{2066}'"] {
            assert!(run(sql).unwrap().contains("invisible"), "{sql:?}");
        }
    }

    #[test]
    fn the_editor_takes_what_an_approval_would_not() {
        let p = proposal("select :id");
        let moved = Connection { read_only: true, ..shop() };
        let saved = Ok(Some((moved.clone(), Access::Scratchpad)));
        assert_eq!(open_refusal(&p, &saved, None), None, "closed: its script");
        assert_eq!(open_refusal(&p, &saved, Some(&place(moved.clone(), None))), None);
        assert!(open_refusal(&p, &saved, Some(&place(shop(), None))).unwrap().contains("earlier settings"));
        assert!(open_refusal(&p, &saved, Some(&place(moved, Some("archive")))).is_some());
        assert!(open_refusal(&Proposal { database: Some("archive".into()), ..p.clone() }, &saved, None).is_some());
        assert!(open_refusal(&p, &Ok(Some((shop(), Access::Disabled))), None).is_some());
    }

    /// Files for a desk, its proposal and the connection it's for.
    struct Files {
        dir: PathBuf,
        connections: PathBuf,
        settings: PathBuf,
        desk: Arc<Desk>,
    }

    impl Files {
        fn new(name: &str) -> Files {
            let dir = std::env::temp_dir().join(format!("yadbc-desk-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let desk = Arc::new(Desk::open(&dir.join("proposals.db"), dir.join("mcp.log")).unwrap());
            let files = Files { connections: dir.join("connections.toml"), settings: dir.join("settings.toml"), dir, desk };
            files.access("scratchpad");
            files
        }

        fn access(&self, agents: &str) {
            let text = format!("[[connection]]\nid = \"c1\"\nname = \"shop\"\nagents = \"{agents}\"\ndriver = \"sqlite\"\npath = \"/shop.db\"\n");
            std::fs::write(&self.connections, text).unwrap();
        }

        /// A new proposal, arriving as a note.
        fn propose(&self, key: &str, sql: &str) -> Proposal {
            let proposed = handoff::Proposed { client: "Codex".into(), title: Some("Set the token to hunter2".into()), sql: sql.into(), target: shop(), at: 0 };
            let note = Note { connection: "c1".into(), database: None, text: sql.into(), proposal: Some(proposed) };
            let file = self.dir.join(key);
            std::fs::write(&file, "").unwrap();
            assert!(self.desk.receive(&file, &note).unwrap() && !file.exists());
            self.desk.list().unwrap().remove(0)
        }

        fn approve(&self, p: &Proposal, session: Result<Session, String>) -> Result<Approved, String> {
            approve(&self.desk, p, &self.connections, &self.settings, Some(&place(shop(), None)), session).map(|(_, approved)| approved)
        }

        fn state(&self, p: &Proposal) -> (State, Option<String>) {
            self.desk.list().unwrap().into_iter().find(|q| q.id == p.id).map(|q| (q.state, q.detail)).unwrap()
        }

        fn outcomes(&self) -> Vec<Outcome> {
            activity::read(&self.dir.join("mcp.log")).iter().rev().filter_map(|(_, l)| l.outcome()).collect()
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn session() -> Result<Session, String> {
        Ok(Session::Sqlite(Sqlite::new(String::new())))
    }

    #[test]
    fn an_approval_is_good_for_one_run() {
        let files = Files::new("once");
        let p = files.propose("1", "delete from t");
        let mut approved = files.approve(&p, session()).unwrap();
        assert!(files.approve(&p, session()).err().unwrap().contains("already decided"), "a second click");
        assert!(approved.starts("delete from t"));
        assert!(!approved.starts("delete from t"), "run again by hand");
        approved.end(Some(3), None);
        assert_eq!(files.state(&p).0, State::Succeeded);
        assert!(files.approve(&p, session()).is_err());
        assert!(!files.desk.decide(&p, State::Declined).unwrap());
        assert_eq!(files.outcomes(), [Outcome::Approved, Outcome::Succeeded]);
    }

    #[test]
    fn a_lost_connection_runs_nothing_or_is_not_retried() {
        let files = Files::new("disconnect");
        let p = files.propose("1", "update users set token = 'hunter2'");
        // Before it could run: still waiting, so it can be approved once the server is back.
        assert!(files.approve(&p, Err("connection refused".into())).err().unwrap().contains("connection refused"));
        assert_eq!(files.state(&p).0, State::Pending);
        // During the run.
        let mut approved = files.approve(&p, session()).unwrap();
        assert!(approved.starts(&p.sql));
        approved.end(None, Some("server closed the connection near 'hunter2'"));
        assert_eq!(files.state(&p), (State::Failed, Some("server closed the connection near '…'".into())));
        assert!(files.approve(&p, session()).is_err());
        assert_eq!(files.outcomes(), [Outcome::Refused, Outcome::Approved, Outcome::Failed]);
        assert!(!std::fs::read_to_string(files.dir.join("mcp.log")).unwrap().contains("hunter2"));
    }

    #[test]
    fn a_tab_closed_early_leaves_the_right_state() {
        let files = Files::new("dropped");
        let (one, two) = (files.propose("1", "select 1"), files.propose("2", "select 2"));
        let mut approved = files.approve(&one, session()).unwrap();
        assert!(!approved.starts("select 1, 2"), "edited: not the proposal");
        drop(approved);
        assert_eq!(files.state(&one).0, State::Canceled);
        let mut approved = files.approve(&two, session()).unwrap();
        approved.starts("select 2");
        drop(approved);
        assert_eq!(files.state(&two).0, State::Interrupted);
        assert!(files.approve(&two, session()).is_err());
    }

    #[test]
    fn a_downgrade_to_disabled_refuses_and_the_log_does_not_name_it() {
        let files = Files::new("disabled");
        let p = files.propose("1", "select 1");
        files.access("disabled");
        assert!(files.approve(&p, session()).err().unwrap().contains("disabled"));
        assert_eq!(files.state(&p).0, State::Pending);
        let log = std::fs::read_to_string(files.dir.join("mcp.log")).unwrap();
        assert!(log.contains("refused") && !log.contains("shop"), "{log}");
        files.access("read-only");
        assert!(files.approve(&p, session()).is_ok());
    }
}
