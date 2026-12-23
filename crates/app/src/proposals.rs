//! Deciding on SQL that agents proposed: whether an approval holds, and what
//! became of the run. No GPUI here.
//!
//! An approval is the person running the SQL, so it needs less than an agent
//! running it would: any access except Disabled will do. Scratchpad only is the
//! level that sends everything here, and a read-only connection refuses writes
//! by itself. Disabled means no SQL from agents at all, so it refuses even what
//! was proposed before.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use yadbc_core::access::{self, Access};
use yadbc_core::activity::{self, Entry, Outcome, REVIEW};
use yadbc_core::connections::Connection;
use yadbc_core::handoff::{self, Note};
use yadbc_core::proposals::{Proposal, Proposals, State, Version};
use yadbc_core::{Dialect, Query, Session, history};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory as _};
use yadbc_sql::redact;

/// Where a proposal would run: a workspace's own connection, which an edit to
/// the saved one doesn't change, and how it's open.
#[derive(Clone)]
pub struct Place {
    pub connection: Connection,
    pub open: handoff::Open,
}

/// A saved connection and what agents may do there, as [`access::current`] reads them.
type Saved = Result<Option<(Connection, Access)>, String>;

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
fn refusal(p: &Proposal, saved: &Saved, place: Option<&Place>) -> Option<String> {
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
fn open_refusal(p: &Proposal, saved: &Saved, place: Option<&Place>) -> Option<String> {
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
    // Some reorder what's shown, some don't show at all, and some look like a
    // line break that ends a comment, but aren't one to the database.
    let hides = |c: char| {
        use GeneralCategory::{Control, Format, LineSeparator, ParagraphSeparator};
        !matches!(c, '\n' | '\t') && matches!(c.general_category(), Control | Format | LineSeparator | ParagraphSeparator)
    };
    sql.contains(hides).then(|| "This has invisible characters that can hide what it does. Ask for it again without them.".into())
}

/// How long to wait before writing an outcome again.
const RETRY: Duration = Duration::from_millis(500);

/// The proposals, and the activity log that says what happened to each.
///
/// Everything here blocks on files, so call it off the UI thread; what became
/// of an [`Approved`] is written on a thread of its own.
pub struct Desk {
    store: Arc<Proposals>,
    log: PathBuf,
    connections: PathBuf,
    settings: PathBuf,
    outcomes: mpsc::Sender<Settled>,
}

/// What became of an approval, to write down.
struct Settled {
    proposal: Proposal,
    state: State,
    /// For the person: can hold what the database said.
    detail: Option<String>,
    /// For the log: can't.
    logged: Option<String>,
}

/// Why a proposal can't run, and whether agents may still use its connection:
/// the log doesn't name one they can't.
struct Refused {
    why: String,
    named: bool,
}

impl Desk {
    pub fn open(store: &Path, log: PathBuf, connections: PathBuf, settings: PathBuf) -> Result<Desk, String> {
        // One from a version that let everyone read it.
        if let Err(e) = yadbc_core::log::make_private(&log) {
            eprintln!("couldn't make the activity log private: {e}");
        }
        let store = Arc::new(Proposals::open(store)?);
        store.interrupt_unfinished().map_err(|e| e.to_string())?;
        let (outcomes, settled) = mpsc::channel::<Settled>();
        std::thread::spawn({
            let (store, log) = (store.clone(), log.clone());
            move || settle_all(&store, &log, &settled)
        });
        Ok(Desk { store, log, connections, settings, outcomes })
    }

    /// The proposals and their version, unless it's still the version `seen`.
    pub fn changed(&self, seen: Option<Version>) -> Result<Option<(Version, Vec<Proposal>)>, String> {
        self.store.changed(seen).map_err(|e| e.to_string())
    }

    /// Keeps the proposal in `note`, then deletes the file; true if it's new.
    /// On an error the file stays, to try again.
    pub fn receive(&self, file: &Path, note: &Note) -> Result<bool, String> {
        let key = file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
        let new = self.store.add(&key, note).map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(file);
        Ok(new)
    }

    /// Notes SQL that was never shown, without naming its connection.
    pub fn discarded(&self, note: &Note) {
        let entry = Entry {
            client: note.proposal.as_ref().map_or("Unknown client", |p| &p.client).into(),
            tool: REVIEW.into(),
            connection: None,
            database: None,
            outcome: Outcome::Refused,
            sql: None,
            error: Some("Agents can't use the connection any more; the SQL was discarded.".into()),
        };
        write(&self.log, &entry);
    }

    pub fn decline(&self, p: &Proposal) -> Result<(), String> {
        match self.store.advance(p, State::Declined, None) {
            Ok(true) => {
                note(&self.log, p, Outcome::Declined, None);
                Ok(())
            }
            Ok(false) => Err(CHANGED.into()),
            Err(e) => Err(format!("That couldn't be saved: {e}")),
        }
    }

    /// Why `p` can't go to the editor now; None if it can.
    pub fn open_refusal(&self, p: &Proposal, place: Option<&Place>) -> Option<String> {
        open_refusal(p, &access::current(&self.connections, &self.settings, &p.connection), place)
    }

    /// Notes that `p` is in the editor, if `put`ting it there worked: else it
    /// still waits. One decided before was a copy, which changes nothing.
    pub fn opened(&self, p: &Proposal, put: Result<(), String>) -> Result<(), String> {
        put.map_err(|e| format!("It wasn't opened: {e}"))?;
        match self.store.advance(p, State::Opened, None) {
            Ok(true) => note(&self.log, p, Outcome::Opened, None),
            Ok(false) => {}
            Err(e) => return Err(format!("The SQL is in the editor, but that couldn't be noted, so it still waits here too: {e}")),
        }
        Ok(())
    }

    /// Reads the connections and settings again to say whether `p` may run at `place`.
    fn check(&self, p: &Proposal, place: Option<&Place>) -> Result<(), Refused> {
        let saved = access::current(&self.connections, &self.settings, &p.connection);
        let Some(why) = refusal(p, &saved, place) else { return Ok(()) };
        Err(Refused { why, named: matches!(&saved, Ok(Some((_, access))) if *access > Access::Disabled) })
    }
}

const CHANGED: &str = "This was already decided, or its SQL changed since it was shown.";

/// Writes down what became of approvals, until the desk is gone. One that
/// can't be written, as when the file is locked, is tried again after a pause
/// without holding up the others: otherwise it would read as having no result.
fn settle_all(store: &Proposals, log: &Path, settled: &mpsc::Receiver<Settled>) {
    // By proposal: only the last outcome of each counts.
    let mut waiting = BTreeMap::new();
    loop {
        let next = match waiting.is_empty() {
            true => settled.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            false => settled.recv_timeout(RETRY),
        };
        let over = matches!(next, Err(mpsc::RecvTimeoutError::Disconnected));
        match next {
            Ok(s) => {
                if let Err(e) = settle(store, log, &s) {
                    eprintln!("couldn't note what became of a proposal, trying again: {e}");
                    waiting.insert(s.proposal.id, s);
                } else {
                    waiting.remove(&s.proposal.id);
                }
            }
            Err(_) => waiting.retain(|_, s| settle(store, log, s).is_err()),
        }
        if over {
            return;
        }
    }
}

fn settle(store: &Proposals, log: &Path, s: &Settled) -> Result<(), String> {
    let settled = store.advance(&s.proposal, s.state, s.detail.as_deref()).map_err(|e| e.to_string())?;
    if settled {
        let outcome = match s.state {
            State::Succeeded => Outcome::Succeeded,
            State::Failed => Outcome::Failed,
            State::Interrupted => Outcome::Interrupted,
            _ => Outcome::Canceled,
        };
        note(log, &s.proposal, outcome, s.logged.as_deref());
    }
    Ok(())
}

/// Logs a decision. Not the title: that's the agent's own words, so there's no
/// telling what to leave out of it.
fn note(log: &Path, p: &Proposal, outcome: Outcome, error: Option<&str>) {
    let entry = Entry {
        client: p.client.clone(),
        tool: REVIEW.into(),
        connection: p.target.as_ref().map(|c| c.name.clone()),
        database: p.database_name(),
        outcome,
        sql: p.target.as_ref().map(|c| redact::sql(&p.sql, c.kind.dialect()).chars().take(300).collect()),
        error: error.map(Into::into),
    };
    write(log, &entry);
}

fn note_refusal(log: &Path, p: &Proposal, refused: &Refused) {
    match refused.named {
        true => note(log, p, Outcome::Refused, Some(&refused.why)),
        false => note(log, &unnamed(p), Outcome::Refused, Some("Agents can't use the connection any more.")),
    }
}

/// `p` without what says which connection it was for.
fn unnamed(p: &Proposal) -> Proposal {
    Proposal { target: None, database: None, ..p.clone() }
}

fn write(log: &Path, entry: &Entry) {
    if let Err(e) = activity::append(log, history::now(), entry) {
        eprintln!("couldn't write the activity log: {e}");
    }
}

/// Approves `p` if it still may run where the person saw it would. `session`
/// is the tab's own connection, made first: when that fails, nothing is
/// approved. Blocking: call off the UI thread.
pub fn approve(desk: &Arc<Desk>, p: &Proposal, place: Option<&Place>, session: Result<Session, String>) -> Result<(Session, Approved), String> {
    if let Err(refused) = desk.check(p, place) {
        note_refusal(&desk.log, p, &refused);
        return Err(refused.why);
    }
    let session = session.map_err(|e| {
        note(&desk.log, p, Outcome::Refused, Some("Couldn't connect."));
        format!("Couldn't connect, so nothing ran: {e}")
    })?;
    match desk.store.advance(p, State::Approved, None) {
        Ok(true) => {
            note(&desk.log, p, Outcome::Approved, None);
            Ok((session, Approved { desk: desk.clone(), proposal: p.clone(), place: place.cloned(), ending: Ending::Unsent }))
        }
        Ok(false) => Err(format!("{CHANGED} Nothing ran.")),
        Err(e) => Err(format!("The approval couldn't be saved, so nothing ran: {e}")),
    }
}

/// Settles whether a cancel or the sending of an approval came first, as they
/// happen on different threads.
#[derive(Default)]
pub struct Dispatch(AtomicU8);

impl Dispatch {
    const SENT: u8 = 1;
    const CANCELED: u8 = 2;

    /// Before the SQL is sent, nothing is; after, [`Self::arrived`] stops it.
    pub fn cancel(&self) {
        self.0.fetch_or(Self::CANCELED, Ordering::SeqCst);
    }

    /// Whether the SQL may be sent: from here on, a cancel is too late to prevent it.
    fn send(&self) -> bool {
        self.0.fetch_or(Self::SENT, Ordering::SeqCst) & Self::CANCELED == 0
    }

    /// Call once whoever shows `query` can cancel it: passes on a cancel that
    /// came while it was on its way there.
    pub fn arrived(&self, query: &Query) {
        if self.0.load(Ordering::SeqCst) & Self::CANCELED != 0 {
            query.cancel();
        }
    }
}

/// How the run of an approval ended. The texts are for the person.
pub enum Ended<'a> {
    /// `open`: its transaction still is.
    Done { open: bool },
    Canceled,
    /// With the database's code for it.
    Failed(&'a str, Option<&'a str>),
    TimedOut(&'a str),
    /// The connection was, before an answer: it may have run.
    Lost(&'a str),
}

impl<'a> Ended<'a> {
    /// An error, and whether the connection is `closed` since. One with a code
    /// is the database's answer, so it's known what happened.
    pub fn failed(message: &'a str, code: Option<&'a str>, closed: bool) -> Self {
        if closed && code.is_none() { Ended::Lost(message) } else { Ended::Failed(message, code) }
    }
}

/// The right to run a proposal, once. Dropping it notes that it never ran, or
/// that its result is unknown.
pub struct Approved {
    desk: Arc<Desk>,
    proposal: Proposal,
    place: Option<Place>,
    ending: Ending,
}

/// What dropping an [`Approved`] means.
enum Ending {
    Unsent,
    Refused(Refused),
    Sent,
    /// Its outcome is noted.
    Over,
}

impl Approved {
    pub fn sql(&self) -> &str {
        &self.proposal.sql
    }

    /// Runs the approved SQL on `session`, the one [`approve`] gave: exactly
    /// what the person saw, whatever an editor holds by now, and only if the
    /// connection and access still allow it. The person may have taken their
    /// time over a confirmation, so this checks right before sending; every
    /// run of an approval goes through here. Blocking: call off the UI thread.
    ///
    /// On an error, also when `dispatch` was canceled first, nothing ran, and
    /// the approval is used up.
    pub fn send(mut self, session: &Session, dispatch: &Dispatch) -> Result<(Approved, Query), String> {
        if let Err(refused) = self.desk.check(&self.proposal, self.place.as_ref()) {
            note_refusal(&self.desk.log, &self.proposal, &refused);
            let why = format!("Not run: {}", refused.why);
            self.ending = Ending::Refused(refused);
            return Err(why);
        }
        if !dispatch.send() {
            return Err("Canceled before it ran.".into());
        }
        self.ending = Ending::Sent;
        // A script can turn a Postgres or MySQL session's own read-only setting off.
        let run = if session.is_read_only() { Session::query_read_only } else { Session::query };
        let query = run(session, self.proposal.sql.clone());
        Ok((self, query))
    }

    /// The run ended.
    pub fn end(mut self, ended: Ended) {
        self.ending = Ending::Over;
        let (state, detail, logged) = match ended {
            Ended::Done { open: false } => (State::Succeeded, None, None),
            Ended::Done { open: true } => (State::Succeeded, Some(UNCOMMITTED.into()), Some(UNCOMMITTED.into())),
            // A cancel can come too late for the server, or after some of the statements.
            Ended::Canceled => (State::Canceled, Some(STOPPED.into()), Some(STOPPED.into())),
            Ended::Failed(message, code) => (State::Failed, Some(message.into()), Some(activity::database_error(code))),
            Ended::TimedOut(message) => (State::Failed, Some(message.into()), Some("Timed out.".into())),
            Ended::Lost(message) => (State::Interrupted, Some(message.into()), Some("The connection was lost. It may have run.".into())),
        };
        self.settle(state, detail, logged, true);
    }

    fn settle(&self, state: State, detail: Option<String>, logged: Option<String>, named: bool) {
        let proposal = if named { self.proposal.clone() } else { unnamed(&self.proposal) };
        // The desk's thread lasts as long as the desk.
        let _ = self.desk.outcomes.send(Settled { proposal, state, detail, logged });
    }
}

impl Drop for Approved {
    fn drop(&mut self) {
        match std::mem::replace(&mut self.ending, Ending::Over) {
            Ending::Over => {}
            Ending::Unsent => self.settle(State::Canceled, Some(UNSENT.into()), Some(UNSENT.into()), true),
            Ending::Refused(r) => self.settle(State::Canceled, Some(r.why), Some(UNSENT.into()), r.named),
            Ending::Sent => self.settle(State::Interrupted, Some(LOST.into()), Some(LOST.into()), true),
        }
    }
}

const UNSENT: &str = "It didn't run.";
const UNCOMMITTED: &str = "Its transaction was still open then: it only counts if you commit it in its tab.";
const STOPPED: &str = "It was already running, so some of it may have taken effect.";
const LOST: &str = "Its tab closed before the result came. It may have run.";

#[cfg(test)]
mod tests {
    use super::*;
    use yadbc_core::{Event, Sqlite};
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
        let open = handoff::Open { id: connection.id.clone(), database: database.map(Into::into), active: true, target: None };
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
        // A column masked since counts as an edit: it changes what a run shows.
        let masked = Connection { masks: yadbc_core::mask::parse("email").unwrap(), ..shop() };
        refused(Ok(Some((masked.clone(), writable))), Some(&here), "earlier settings");
        refused(Ok(Some((masked.clone(), writable))), Some(&place(masked, None)), "has changed");
        // An older server's note doesn't say what it was for.
        assert!(refusal(&Proposal { target: None, ..p }, &ok(writable), Some(&here)).is_some());
    }

    #[test]
    fn only_sql_that_runs_as_shown_can_be_approved() {
        let run = |sql: &str| refusal(&proposal(sql), &Ok(Some((shop(), Access::ReadOnly))), Some(&place(shop(), None)));
        assert_eq!(run("select 'é ✓ :no', x\n\tfrom t"), None);
        assert!(run("delete from t where id = :id").unwrap().contains(":name"));
        let hidden = [0..=8, 0x0b..=0x1f, 0x7f..=0x9f, 0xad..=0xad, 0x61c..=0x61c, 0x200b..=0x200f, 0x2028..=0x202e, 0x2060..=0x2064, 0x2066..=0x2069, 0xfeff..=0xfeff];
        for c in hidden.into_iter().flatten().filter_map(char::from_u32) {
            assert!(run(&format!("select 1 -- x{c} y")).unwrap().contains("invisible"), "{c:?}");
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
        desk: Arc<Desk>,
    }

    impl Files {
        fn new(name: &str) -> Files {
            let dir = std::env::temp_dir().join(format!("yadbc-desk-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (connections, settings) = (dir.join("connections.toml"), dir.join("settings.toml"));
            rusqlite::Connection::open(dir.join("shop.db")).unwrap().execute_batch("create table t (a int); insert into t values (1), (2), (3)").unwrap();
            let desk = Arc::new(Desk::open(&dir.join("proposals.db"), dir.join("mcp.log"), connections.clone(), settings).unwrap());
            let files = Files { connections, dir, desk };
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
            self.list().remove(0)
        }

        fn list(&self) -> Vec<Proposal> {
            self.desk.changed(None).unwrap().unwrap().1
        }

        fn approve(&self, p: &Proposal, session: Result<Session, String>) -> Result<Approved, String> {
            approve(&self.desk, p, Some(&place(shop(), None)), session).map(|(_, approved)| approved)
        }

        /// The state once what became of an approval is written, which its own thread does.
        fn state(&self, p: &Proposal) -> (State, Option<String>) {
            for _ in 0..500 {
                let now = self.list().into_iter().find(|q| q.id == p.id).unwrap();
                if now.state != State::Approved {
                    return (now.state, now.detail);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no outcome was written");
        }

        /// A tab's connection, to a table `t` with three rows.
        fn session(&self) -> Session {
            Session::Sqlite(Sqlite::new(self.dir.join("shop.db").to_string_lossy().into_owned()))
        }

        fn rows(&self) -> i64 {
            rusqlite::Connection::open(self.dir.join("shop.db")).unwrap().query_row("select count(*) from t", [], |r| r.get(0)).unwrap()
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.join("mcp.log")).unwrap_or_default()
        }

        /// The log's outcomes, once there are `n`: written right after the state.
        fn outcomes(&self, n: usize) -> Vec<Outcome> {
            let read = || activity::read(&self.dir.join("mcp.log")).iter().rev().filter_map(|(_, l)| l.outcome()).collect::<Vec<_>>();
            for _ in 0..500 {
                if read().len() >= n {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            read()
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Reads a run to its end, as a tab does, and says how it went.
    fn finish((approved, query): (Approved, Query)) {
        loop {
            match query.events.recv_blocking().expect("an end") {
                Event::Done { .. } => return approved.end(Ended::Done { open: false }),
                Event::Error { message, code, .. } => return approved.end(Ended::failed(&message, code.as_deref(), false)),
                Event::Canceled => return approved.end(Ended::Canceled),
                _ => {}
            }
        }
    }

    #[test]
    fn an_approval_is_good_for_one_run_of_its_own_sql() {
        let files = Files::new("once");
        let p = files.propose("1", "delete from t where a = 1");
        let approved = files.approve(&p, Ok(files.session())).unwrap();
        assert!(files.approve(&p, Ok(files.session())).err().unwrap().contains("already decided"), "a second click");
        // Nothing the tab holds by now gets a say: `send` takes no SQL.
        finish(approved.send(&files.session(), &Dispatch::default()).unwrap());
        assert_eq!((files.state(&p).0, files.rows()), (State::Succeeded, 2));
        assert!(files.approve(&p, Ok(files.session())).is_err());
        assert!(files.desk.decline(&p).is_err());
        assert_eq!(files.outcomes(2), [Outcome::Approved, Outcome::Succeeded]);
    }

    #[test]
    fn an_approval_never_writes_through_a_read_only_connection() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let connect = |url: &str| Session::Pg(gpui_kit::block_on(yadbc_core::Pg::connect_url(url)).unwrap());
        let (writer, reader) = (connect(&url), connect(&format!("{url}?options=-c%20default_transaction_read_only%3Don")));
        let rows = || {
            let rs = gpui_kit::block_on(yadbc_core::schema::collect(writer.query("select count(*) from yadbc_approved".into()))).unwrap();
            rs.get(0, 0).unwrap().to_string()
        };
        gpui_kit::block_on(yadbc_core::schema::collect(writer.query("drop table if exists yadbc_approved; create table yadbc_approved (a int)".into()))).unwrap();
        assert!(reader.is_read_only());
        let files = Files::new("read-only");
        let p = files.propose("1", "begin read write; insert into yadbc_approved values (1); commit");
        let approved = files.approve(&p, Ok(reader.clone())).unwrap();
        finish(approved.send(&reader, &Dispatch::default()).unwrap());
        assert_eq!((files.state(&p).0, rows().as_str()), (State::Failed, "0"));
    }

    #[test]
    fn only_the_sql_on_screen_is_approved() {
        let files = Files::new("shown");
        let p = files.propose("1", "delete from t");
        let shown = Proposal { sql: "select 1".into(), ..p.clone() };
        assert!(files.approve(&shown, Ok(files.session())).err().unwrap().contains("changed since it was shown"));
        assert_eq!((files.state(&p).0, files.rows()), (State::Pending, 3));
    }

    #[test]
    fn access_is_checked_again_after_a_confirmation() {
        let moved = |files: &Files| {
            let text = std::fs::read_to_string(&files.connections).unwrap();
            std::fs::write(&files.connections, text.replace("/shop.db", "/prod.db")).unwrap();
        };
        type Change<'a> = (&'a str, &'a dyn Fn(&Files), &'a str);
        let changes: [Change; 3] = [
            ("disabled", &|f| f.access("disabled"), "disabled"),
            ("moved", &moved, "earlier settings"),
            ("deleted", &|f| std::fs::write(&f.connections, "").unwrap(), "deleted"),
        ];
        for (name, change, why) in changes {
            let files = Files::new(&format!("recheck-{name}"));
            let p = files.propose("1", "delete from t");
            let approved = files.approve(&p, Ok(files.session())).unwrap();
            // The tab asks about the missing `where`; meanwhile:
            change(&files);
            let e = approved.send(&files.session(), &Dispatch::default()).err().expect("refused");
            assert!(e.contains(why), "{name}: {e}");
            let (state, detail) = files.state(&p);
            assert_eq!((state, files.rows()), (State::Canceled, 3), "{name}");
            assert!(detail.unwrap().contains(why), "{name}");
            assert_eq!(files.outcomes(3), [Outcome::Approved, Outcome::Refused, Outcome::Canceled]);
            if name != "moved" {
                let after = files.log().lines().skip(1).collect::<String>();
                assert!(!after.contains("shop"), "{name}: {after}");
            }
        }
    }

    #[test]
    fn a_lost_connection_runs_nothing_or_is_not_retried() {
        let files = Files::new("disconnect");
        let p = files.propose("1", "update users set token = 'hunter2'");
        // Before it could run: still waiting, so it can be approved once the server is back.
        assert!(files.approve(&p, Err("no user hunter2".into())).err().unwrap().contains("no user hunter2"));
        assert_eq!(files.state(&p).0, State::Pending);
        // During the run. The person sees what the database said; the log doesn't.
        let (approved, _query) = files.approve(&p, Ok(files.session())).unwrap().send(&files.session(), &Dispatch::default()).unwrap();
        approved.end(Ended::failed("token=hunter2", Some("P0001"), false));
        assert_eq!(files.state(&p), (State::Failed, Some("token=hunter2".into())));
        assert!(files.approve(&p, Ok(files.session())).is_err());
        assert_eq!(files.outcomes(3), [Outcome::Refused, Outcome::Approved, Outcome::Failed]);
        let log = files.log();
        assert!(!log.contains("hunter2") && log.contains("P0001") && log.contains("shop.db"), "{log}");
    }

    #[test]
    fn a_tab_closed_early_leaves_the_right_state() {
        let files = Files::new("dropped");
        let (one, two) = (files.propose("1", "select 1"), files.propose("2", "select 2"));
        drop(files.approve(&one, Ok(files.session())).unwrap());
        assert_eq!(files.state(&one).0, State::Canceled);
        drop(files.approve(&two, Ok(files.session())).unwrap().send(&files.session(), &Dispatch::default()).unwrap());
        assert_eq!(files.state(&two).0, State::Interrupted);
        assert!(files.approve(&two, Ok(files.session())).is_err());
    }

    /// Makes every write to the store fail until it's called with `false`.
    fn broken(files: &Files, broken: bool) {
        let (from, to) = if broken { ("proposals", "away") } else { ("away", "proposals") };
        rusqlite::Connection::open(files.dir.join("proposals.db")).unwrap().execute_batch(&format!("alter table {from} rename to {to}")).unwrap();
    }

    #[test]
    fn an_outcome_that_could_not_be_written_is_tried_again() {
        let files = Files::new("retry");
        let p = files.propose("1", "select 1");
        let sent = files.approve(&p, Ok(files.session())).unwrap().send(&files.session(), &Dispatch::default()).unwrap();
        broken(&files, true);
        let started = std::time::Instant::now();
        finish(sent);
        assert!(started.elapsed() < Duration::from_secs(2), "the tab doesn't wait for the store");
        std::thread::sleep(Duration::from_millis(100));
        broken(&files, false);
        assert_eq!(files.state(&p).0, State::Succeeded);
    }

    #[test]
    fn an_outcome_that_keeps_failing_does_not_hold_up_others() {
        let files = Files::new("stuck");
        let (one, two) = (files.propose("1", "select 1"), files.propose("2", "select 2"));
        let send = |p: &Proposal| files.approve(p, Ok(files.session())).unwrap().send(&files.session(), &Dispatch::default()).unwrap();
        let (first, second) = (send(&one), send(&two));
        let db = rusqlite::Connection::open(files.dir.join("proposals.db")).unwrap();
        db.execute_batch(&format!("create trigger stuck before update on proposals when old.id = {} begin select raise(abort, 'damaged'); end", one.id)).unwrap();
        finish(first);
        finish(second);
        assert_eq!(files.state(&two).0, State::Succeeded);
        db.execute_batch("drop trigger stuck").unwrap();
        assert_eq!(files.state(&one).0, State::Succeeded);
    }

    #[test]
    fn a_cancel_before_sending_sends_nothing() {
        let files = Files::new("cancel-first");
        let p = files.propose("1", "delete from t");
        let dispatch = Dispatch::default();
        let approved = files.approve(&p, Ok(files.session())).unwrap();
        dispatch.cancel();
        assert!(approved.send(&files.session(), &dispatch).err().unwrap().contains("Canceled"));
        assert_eq!((files.state(&p).0, files.rows()), (State::Canceled, 3));
    }

    #[test]
    fn a_cancel_after_sending_stops_the_query() {
        let files = Files::new("cancel-late");
        // Long enough to still run when the tab gets it.
        let p = files.propose("1", "insert into t with recursive c(x) as (select 1 union all select x + 1 from c where x < 1000000000) select x from c");
        let dispatch = Dispatch::default();
        let (approved, query) = files.approve(&p, Ok(files.session())).unwrap().send(&files.session(), &dispatch).unwrap();
        // The query exists, but the tab doesn't have it yet.
        dispatch.cancel();
        std::thread::sleep(Duration::from_millis(100));
        dispatch.arrived(&query);
        finish((approved, query));
        assert_eq!((files.state(&p).0, files.rows()), (State::Canceled, 3));
    }

    #[test]
    fn a_run_canceled_too_late_is_not_said_to_have_done_nothing() {
        let files = Files::new("cancel-half");
        // Each statement is saved by itself, so the first one stays. The second adds a
        // single row, late: with many, SQLite's cache fills and locks out `rows`.
        let p = files.propose("1", "delete from t where a = 1; insert into t with recursive c(x) as (select 1 union all select x + 1 from c where x < 1000000000) select max(x) from c");
        let (approved, query) = files.approve(&p, Ok(files.session())).unwrap().send(&files.session(), &Dispatch::default()).unwrap();
        for _ in 0..500 {
            if files.rows() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        query.cancel();
        finish((approved, query));
        assert_eq!((files.state(&p), files.rows()), ((State::Canceled, Some(STOPPED.into())), 2));
        assert_eq!(files.outcomes(2), [Outcome::Approved, Outcome::Canceled]);
        assert!(files.log().contains(STOPPED));
    }

    #[test]
    fn a_question_or_timeout_added_since_refuses_the_open_tab() {
        use std::num::NonZeroU32;
        use yadbc_core::connections::Confirm;
        let p = proposal("select 1");
        for stricter in [Connection { confirm: Confirm::Writes, ..shop() }, Connection { timeout: NonZeroU32::new(5), ..shop() }] {
            let saved = Ok(Some((stricter.clone(), Access::Scratchpad)));
            assert!(refusal(&p, &saved, Some(&place(shop(), None))).unwrap().contains("earlier settings"));
            assert!(refusal(&p, &saved, Some(&place(stricter.clone(), None))).unwrap().contains("has changed"));
            let again = Proposal { target: Some(stricter.clone()), ..p.clone() };
            assert_eq!(refusal(&again, &saved, Some(&place(stricter, None))), None);
        }
    }

    #[test]
    fn an_end_says_whether_it_may_count() {
        let files = Files::new("ends");
        let ends = [
            (Ended::Done { open: true }, State::Succeeded, "only counts if you commit", "commit"),
            (Ended::TimedOut("Timed out after 2 s: hunter2"), State::Failed, "after 2 s", "Timed out."),
            (Ended::failed("closed: hunter2", None, true), State::Interrupted, "closed", "It may have run."),
            // The server closed it, but said why first.
            (Ended::failed("terminated: hunter2", Some("57P01"), true), State::Failed, "terminated", "57P01"),
        ];
        for (i, (end, state, detail, logged)) in ends.into_iter().enumerate() {
            let p = files.propose(&i.to_string(), "select 1");
            let (approved, _query) = files.approve(&p, Ok(files.session())).unwrap().send(&files.session(), &Dispatch::default()).unwrap();
            approved.end(end);
            let (got, why) = files.state(&p);
            assert_eq!(got, state);
            assert!(why.unwrap().contains(detail));
            files.outcomes(2 * i + 2);
            let log = files.log();
            assert!(log.lines().last().unwrap().contains(logged) && !log.contains("hunter2"), "{log}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_old_log_is_private_once_the_app_starts() {
        use std::os::unix::fs::PermissionsExt as _;
        let files = Files::new("old-log");
        let logs = ["mcp.log", "mcp.log.1"].map(|n| files.dir.join(n));
        for log in &logs {
            std::fs::write(log, "").unwrap();
            std::fs::set_permissions(log, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let _desk = Desk::open(&files.dir.join("proposals.db"), logs[0].clone(), files.connections.clone(), files.dir.join("settings.toml")).unwrap();
        for log in &logs {
            assert_eq!(std::fs::metadata(log).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn a_note_that_could_not_be_kept_stays() {
        let files = Files::new("note");
        let note = Note { connection: "c1".into(), database: None, text: "select 1".into(), proposal: None };
        let file = files.dir.join("1.sql-note");
        std::fs::write(&file, "").unwrap();
        broken(&files, true);
        assert!(files.desk.receive(&file, &note).is_err());
        assert!(file.exists());
        broken(&files, false);
        assert_eq!(files.desk.receive(&file, &note), Ok(true));
        assert!(!file.exists());
    }

    #[test]
    fn sql_that_did_not_reach_the_editor_still_waits() {
        let files = Files::new("open");
        let p = files.propose("1", "select 1");
        assert!(files.desk.opened(&p, Err("too many connections".into())).unwrap_err().contains("too many connections"));
        assert_eq!(files.state(&p).0, State::Pending);
        assert_eq!(files.log(), "");
        files.desk.opened(&p, Ok(())).unwrap();
        assert_eq!(files.state(&p).0, State::Opened);
        // A copy of a decided one changes nothing.
        files.desk.opened(&p, Ok(())).unwrap();
        assert_eq!(files.outcomes(1), [Outcome::Opened]);
    }

    #[test]
    fn a_downgrade_to_disabled_refuses_and_the_log_does_not_name_it() {
        let files = Files::new("disabled");
        let p = files.propose("1", "select 1");
        files.access("disabled");
        assert!(files.approve(&p, Ok(files.session())).err().unwrap().contains("disabled"));
        assert_eq!(files.state(&p).0, State::Pending);
        let log = files.log();
        assert!(log.contains("refused") && !log.contains("shop"), "{log}");
        files.access("read-only");
        assert!(files.approve(&p, Ok(files.session())).is_ok());
    }
}
