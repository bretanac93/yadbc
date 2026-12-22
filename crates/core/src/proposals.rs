//! SQL agents proposed, and what became of each, in a SQLite file.
//!
//! Only a person moves a proposal out of [`State::Pending`], and only once:
//! [`Proposals::advance`] is a single conditional update, so a second
//! approval, from another click, another window or after a restart, finds
//! nothing to approve.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Row, params};

use crate::connections::Connection;
use crate::handoff::{self, Note};
use crate::history::now;
use crate::private;

/// `~/.local/share/yadbc/proposals.db` on Linux; the platform's data dir elsewhere.
pub fn default_path() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("proposals.db")
}

/// Decided proposals kept; older ones go as new ones arrive. Pending ones stay.
const KEEP: i64 = 200;

/// The longest SQL a proposal can hold, in bytes: more than anyone reviews.
const MAX_SQL: usize = 100_000;

/// The most that can wait for review: a client in a loop mustn't fill the disk.
const MAX_WAITING: usize = 50;

/// Whether one more proposal of `sql` fits, counting those the app hasn't
/// taken in yet. For the MCP server, before it queues one.
///
/// # Errors
/// Why it doesn't fit and what the agent can do, or that nobody can tell.
pub fn room(inbox: &Path, store: &Path, sql: &str) -> Result<(), String> {
    if sql.len() > MAX_SQL {
        return Err(format!("This SQL has {} bytes, and a proposal can hold {MAX_SQL}. Propose it in smaller parts.", sql.len()));
    }
    let kept = waiting(store).map_err(|_| "The proposals waiting for review couldn't be read, so nothing was added. Try again; if it keeps failing, tell the person.")?;
    if kept + handoff::queued(inbox) >= MAX_WAITING {
        return Err(format!("{MAX_WAITING} proposals already wait for review, the most there can be. Ask the person to go through them in yadbc, then try again."));
    }
    Ok(())
}

fn waiting(store: &Path) -> rusqlite::Result<usize> {
    if !store.exists() {
        return Ok(0);
    }
    let db = rusqlite::Connection::open_with_flags(store, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.query_row("select count(*) from proposals where state = 'pending'", [], |r| r.get::<_, i64>(0)).map(|n| n as usize)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Waiting for the person.
    Pending,
    /// Approved, with no result yet.
    Approved,
    Succeeded,
    Failed,
    /// Approved, then stopped or never started.
    Canceled,
    /// Approved, but yadbc or its tab closed before the result came: it may have run.
    Interrupted,
    Declined,
    /// Taken to the editor, where it's the person's own SQL.
    Opened,
}

impl State {
    pub const ALL: [State; 8] = [
        State::Pending,
        State::Approved,
        State::Succeeded,
        State::Failed,
        State::Canceled,
        State::Interrupted,
        State::Declined,
        State::Opened,
    ];

    pub fn label(self) -> &'static str {
        match self {
            State::Pending => "Waiting for review",
            State::Approved => "Approved, no result yet",
            State::Succeeded => "Approved and ran",
            State::Failed => "Approved, but failed",
            State::Canceled => "Approved, then canceled",
            State::Interrupted => "Approved, result unknown",
            State::Declined => "Declined",
            State::Opened => "Opened in the editor",
        }
    }

    /// As stored.
    fn name(self) -> &'static str {
        match self {
            State::Pending => "pending",
            State::Approved => "approved",
            State::Succeeded => "succeeded",
            State::Failed => "failed",
            State::Canceled => "canceled",
            State::Interrupted => "interrupted",
            State::Declined => "declined",
            State::Opened => "opened",
        }
    }

    /// Nothing leads back to `Pending`, and only it leads to `Approved`.
    fn leads_to(self, next: State) -> bool {
        use State::*;
        match self {
            Pending => matches!(next, Approved | Declined | Opened),
            Approved => matches!(next, Succeeded | Failed | Canceled | Interrupted),
            // Another window starting up marks a run still going; its result counts.
            Interrupted => matches!(next, Succeeded | Failed | Canceled),
            Succeeded | Failed | Canceled | Declined | Opened => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub id: i64,
    /// Who sent it, as the client named itself: not verified.
    pub client: String,
    pub title: Option<String>,
    pub sql: String,
    /// The saved connection's id.
    pub connection: String,
    /// The database switched to; `None` for the connection's own.
    pub database: Option<String>,
    /// The connection at the time; `None` when an older server sent it.
    pub target: Option<Connection>,
    /// Seconds since the Unix epoch.
    pub proposed_at: u64,
    pub state: State,
    pub decided_at: Option<u64>,
    /// Why it failed or never ran.
    pub detail: Option<String>,
}

impl Proposal {
    /// The connection's name at the time; "The connection" if an older server sent it.
    pub fn name(&self) -> String {
        self.target.as_ref().map_or("The connection".into(), |c| format!("“{}”", c.name))
    }

    /// The database it's for, the connection's own included.
    pub fn database_name(&self) -> Option<String> {
        match &self.target {
            Some(c) => c.database(self.database.as_deref()),
            None => self.database.clone(),
        }
    }
}

/// Differs once anyone changed the store: other connections' commits, and
/// rows changed by this one.
pub type Version = (i64, u64);

pub struct Proposals {
    db: Mutex<rusqlite::Connection>,
}

impl Proposals {
    /// # Errors
    /// When the file can't be opened or made private, or isn't a proposals file.
    pub fn open(path: &Path) -> Result<Proposals, String> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Before SQLite makes it: the files it keeps beside this one get the same permissions.
        let private = private::open(std::fs::OpenOptions::new().create(true).append(true), path).and_then(|_| {
            ["-wal", "-shm"].into_iter().try_for_each(|end| private::restrict(Path::new(&format!("{}{end}", path.display()))))
        });
        private.map_err(|e| format!("{}: {e}", path.display()))?;
        Self::connect(path).map_err(|e| e.to_string())
    }

    fn connect(path: &Path) -> rusqlite::Result<Proposals> {
        let db = rusqlite::Connection::open(path)?;
        // Full, unlike the history: an approval lost in a power cut could be given again.
        db.execute_batch(
            "pragma journal_mode = wal;
             pragma synchronous = full;
             create table if not exists proposals (
                 id integer primary key autoincrement,
                 note text not null unique,
                 client text not null,
                 title text,
                 sql text not null,
                 connection text not null,
                 database text,
                 target text,
                 proposed_at integer not null,
                 state text not null,
                 decided_at integer,
                 detail text
             );",
        )?;
        Ok(Proposals { db: Mutex::new(db) })
    }

    /// Adds the proposal in `note`, pending; false if it was added before.
    /// `key` is the note's file name, so a note read twice is one proposal.
    ///
    /// # Errors
    /// When the file can't be written.
    pub fn add(&self, key: &str, note: &Note) -> rusqlite::Result<bool> {
        let db = self.db.lock().unwrap();
        let sent = note.proposal.as_ref();
        let added = db.execute(
            "insert or ignore into proposals (note, client, title, sql, connection, database, target, proposed_at, state)
             values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending')",
            params![
                key,
                sent.map_or("Unknown client", |s| &s.client),
                sent.and_then(|s| s.title.as_ref()),
                sent.map_or(note.text.trim(), |s| &s.sql),
                note.connection,
                note.database,
                sent.map(|s| serde_json::to_string(&s.target).expect("a connection is plain data with text keys")),
                sent.map_or_else(now, |s| s.at) as i64,
            ],
        )?;
        db.execute(
            "delete from proposals where state in ('succeeded', 'failed', 'canceled', 'interrupted', 'declined', 'opened') and id <=
             (select id from proposals where state not in ('pending', 'approved') order by id desc limit 1 offset ?1)",
            [KEEP],
        )?;
        Ok(added == 1)
    }

    /// Pending ones first, then the decided, each newest first.
    ///
    /// # Errors
    /// When the file can't be read.
    pub fn list(&self) -> rusqlite::Result<Vec<Proposal>> {
        list(&self.db.lock().unwrap())
    }

    /// The list and its version, unless it's still the version `seen`.
    ///
    /// # Errors
    /// When the file can't be read.
    pub fn changed(&self, seen: Option<Version>) -> rusqlite::Result<Option<(Version, Vec<Proposal>)>> {
        let db = self.db.lock().unwrap();
        // Before the list: a change in between only means reading it again.
        let version = (db.query_row("pragma data_version", [], |r| r.get(0))?, db.total_changes());
        if seen == Some(version) {
            return Ok(None);
        }
        Ok(Some((version, list(&db)?)))
    }

    /// Moves `p` to `next`; false if its state doesn't lead there, such as an
    /// approval of one already decided, or if the person decided on other SQL
    /// than what's stored. On `true` for [`State::Approved`], the caller, and
    /// no one else, may run `p.sql`.
    ///
    /// # Errors
    /// When the file can't be written: the state is then as before.
    pub fn advance(&self, p: &Proposal, next: State, detail: Option<&str>) -> rusqlite::Result<bool> {
        let from: Vec<String> = State::ALL.into_iter().filter(|s| s.leads_to(next)).map(|s| format!("'{}'", s.name())).collect();
        let sql = format!("update proposals set state = ?2, decided_at = ?3, detail = ?4 where id = ?1 and (state <> 'pending' or sql = ?5) and state in ({})", from.join(", "));
        let changed = self.db.lock().unwrap().execute(&sql, params![p.id, next.name(), now() as i64, detail, p.sql])?;
        Ok(changed == 1)
    }

    /// At start: approved ones without a result were cut off when yadbc last closed.
    ///
    /// # Errors
    /// When the file can't be written.
    pub fn interrupt_unfinished(&self) -> rusqlite::Result<()> {
        self.db.lock().unwrap().execute("update proposals set state = 'interrupted' where state = 'approved'", []).map(|_| ())
    }
}

fn list(db: &rusqlite::Connection) -> rusqlite::Result<Vec<Proposal>> {
    let mut stmt = db.prepare_cached(
        "select id, client, title, sql, connection, database, target, proposed_at, state, decided_at, detail
         from proposals order by state <> 'pending', id desc",
    )?;
    stmt.query_map([], read)?.collect()
}

fn read(r: &Row) -> rusqlite::Result<Proposal> {
    let state: String = r.get(8)?;
    let target: Option<String> = r.get(6)?;
    Ok(Proposal {
        id: r.get(0)?,
        client: r.get(1)?,
        title: r.get(2)?,
        sql: r.get(3)?,
        connection: r.get(4)?,
        database: r.get(5)?,
        // Unreadable counts as unknown: it can't be approved then.
        target: target.and_then(|json| serde_json::from_str(&json).ok()),
        proposed_at: r.get::<_, i64>(7)? as u64,
        // One a newer version added: decided, in a way this one can't name.
        state: State::ALL.into_iter().find(|s| s.name() == state).unwrap_or(State::Interrupted),
        decided_at: r.get::<_, Option<i64>>(9)?.map(|t| t as u64),
        detail: r.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::{Kind, ServerSettings};
    use crate::handoff::Proposed;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yadbc-proposals-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn shop() -> Connection {
        let server = ServerSettings { host: "db".into(), user: "app".into(), ..ServerSettings::default() };
        Connection { id: "c1".into(), read_only: true, ..Connection::new("shop".into(), Kind::Postgres(server)) }
    }

    fn note(sql: &str) -> Note {
        let proposal = Proposed { client: "Codex".into(), title: None, sql: sql.into(), target: shop(), at: 7 };
        Note { connection: "c1".into(), database: Some("archive".into()), text: format!("-- Codex\n{sql}\n"), proposal: Some(proposal) }
    }

    #[test]
    fn a_proposal_is_approved_once_even_after_a_restart() {
        let dir = dir("once");
        let path = dir.join("proposals.db");
        let store = Proposals::open(&path).unwrap();
        assert!(store.add("1", &note("delete from t")).unwrap());
        assert!(!store.add("1", &note("delete from t")).unwrap(), "the same note again");
        let p = store.list().unwrap().remove(0);

        // Eight windows at once: one gets it.
        let won = std::thread::scope(|s| {
            let tries: Vec<_> = (0..8).map(|_| s.spawn(|| Proposals::open(&path).unwrap().advance(&p, State::Approved, None).unwrap())).collect();
            tries.into_iter().map(|t| t.join().unwrap()).filter(|won| *won).count()
        });
        assert_eq!(won, 1);

        drop(store);
        let store = Proposals::open(&path).unwrap();
        store.interrupt_unfinished().unwrap();
        assert_eq!(store.list().unwrap()[0].state, State::Interrupted);
        for next in [State::Approved, State::Declined, State::Opened] {
            assert!(!store.advance(&p, next, None).unwrap(), "{next:?}");
        }
        // The window that was running it reports after all.
        assert!(store.advance(&p, State::Failed, Some("connection lost")).unwrap());
        assert!(!store.advance(&p, State::Approved, None).unwrap());
        let got = store.list().unwrap().remove(0);
        assert_eq!((got.state, got.detail.as_deref(), got.sql.as_str()), (State::Failed, Some("connection lost"), "delete from t"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn declined_or_opened_ones_cannot_run() {
        let dir = dir("decided");
        let store = Proposals::open(&dir.join("proposals.db")).unwrap();
        for (key, decision) in [("1", State::Declined), ("2", State::Opened)] {
            store.add(key, &note("select 1")).unwrap();
            let p = store.list().unwrap().remove(0);
            assert!(!store.advance(&p, State::Succeeded, None).unwrap(), "a result needs an approval");
            assert!(store.advance(&p, decision, None).unwrap());
            assert!(!store.advance(&p, State::Approved, None).unwrap(), "{decision:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_decided_ones_go_and_pending_ones_stay() {
        let dir = dir("keep");
        let store = Proposals::open(&dir.join("proposals.db")).unwrap();
        store.add("waiting", &note("select 'waiting'")).unwrap();
        for i in 0..KEEP + 5 {
            store.add(&i.to_string(), &note("select 1")).unwrap();
            let p = store.list().unwrap().remove(0);
            store.advance(&p, State::Declined, None).unwrap();
        }
        // An older server's note has only its text.
        store.add("old", &Note { proposal: None, ..note("select 2") }).unwrap();
        let all = store.list().unwrap();
        assert_eq!(all.len() as i64, KEEP + 2);
        assert_eq!((all[0].sql.as_str(), &all[0].target), ("-- Codex\nselect 2", &None));
        assert_eq!(all[1].sql, "select 'waiting'");
        assert!(all[1].target.as_ref().is_some_and(|c| c.same_target(&shop())), "the connection reads back as it was");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_decision_is_only_for_the_sql_that_was_shown() {
        let dir = dir("shown");
        let path = dir.join("proposals.db");
        let store = Proposals::open(&path).unwrap();
        store.add("1", &note("select 1")).unwrap();
        let shown = store.list().unwrap().remove(0);
        // Another program with the file open.
        rusqlite::Connection::open(&path).unwrap().execute("update proposals set sql = 'drop table t'", []).unwrap();
        assert!(!store.advance(&shown, State::Approved, None).unwrap());
        let now = store.list().unwrap().remove(0);
        assert_eq!((now.state, now.sql.as_str()), (State::Pending, "drop table t"));
        assert!(store.advance(&now, State::Approved, None).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_list_is_read_again_only_after_a_change() {
        let dir = dir("version");
        let path = dir.join("proposals.db");
        let (store, other) = (Proposals::open(&path).unwrap(), Proposals::open(&path).unwrap());
        let (seen, _) = store.changed(None).unwrap().unwrap();
        assert!(store.changed(Some(seen)).unwrap().is_none());
        store.add("1", &note("select 1")).unwrap();
        let (seen, items) = store.changed(Some(seen)).unwrap().expect("our own change");
        assert!(store.changed(Some(seen)).unwrap().is_none());
        other.advance(&items[0], State::Declined, None).unwrap();
        let (_, items) = store.changed(Some(seen)).unwrap().expect("another window's");
        assert_eq!(items[0].state, State::Declined);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_flood_of_proposals_is_refused() {
        let dir = dir("room");
        let (inbox, path) = (dir.join("inbox"), dir.join("proposals.db"));
        assert_eq!(room(&inbox, &path, "select 1"), Ok(()), "the app never ran");
        assert!(room(&inbox, &path, &"x".repeat(MAX_SQL + 1)).unwrap_err().contains("smaller parts"));
        assert_eq!(room(&inbox, &path, &"x".repeat(MAX_SQL)), Ok(()));
        let store = Proposals::open(&path).unwrap();
        for i in 0..MAX_WAITING - 1 {
            store.add(&i.to_string(), &note("select 1")).unwrap();
        }
        assert_eq!(room(&inbox, &path, "select 1"), Ok(()));
        // The last place goes to a note the app hasn't taken in yet.
        handoff::send(&inbox, &note("select 1")).unwrap();
        assert!(room(&inbox, &path, "select 1").unwrap_err().contains("Ask the person"));
        store.advance(&store.list().unwrap()[0], State::Declined, None).unwrap();
        assert_eq!(room(&inbox, &path, "select 1"), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_the_store_an_old_one_too() {
        let dir = dir("private");
        let path = dir.join("proposals.db");
        let beside = |end: &str| dir.join(format!("proposals.db{end}"));
        let store = Proposals::open(&path).unwrap();
        store.add("1", &note("select 1")).unwrap();
        for end in ["", "-wal", "-shm"] {
            private::assert_private(&beside(end));
            private::expose(&beside(end));
        }
        let _again = Proposals::open(&path).unwrap();
        for end in ["", "-wal", "-shm"] {
            private::assert_private(&beside(end));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
