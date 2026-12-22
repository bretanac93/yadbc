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
use crate::handoff::Note;
use crate::history::now;

/// `~/.local/share/yadbc/proposals.db` on Linux; the platform's data dir elsewhere.
pub fn default_path() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("yadbc").join("proposals.db")
}

/// Decided proposals kept; older ones go as new ones arrive. Pending ones stay.
const KEEP: i64 = 200;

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
}

pub struct Proposals {
    db: Mutex<rusqlite::Connection>,
}

impl Proposals {
    /// # Errors
    /// When the file can't be opened or isn't a proposals file.
    pub fn open(path: &Path) -> rusqlite::Result<Proposals> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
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
        let db = self.db.lock().unwrap();
        let mut stmt = db.prepare_cached(
            "select id, client, title, sql, connection, database, target, proposed_at, state, decided_at, detail
             from proposals order by state <> 'pending', id desc",
        )?;
        stmt.query_map([], read)?.collect()
    }

    /// Moves a proposal to `next`; false if its state doesn't lead there, such
    /// as an approval of one already decided. On `true` for
    /// [`State::Approved`], the caller, and no one else, may run it.
    ///
    /// # Errors
    /// When the file can't be written: the state is then as before.
    pub fn advance(&self, id: i64, next: State, detail: Option<&str>) -> rusqlite::Result<bool> {
        let from: Vec<String> = State::ALL.into_iter().filter(|s| s.leads_to(next)).map(|s| format!("'{}'", s.name())).collect();
        let sql = format!("update proposals set state = ?2, decided_at = ?3, detail = ?4 where id = ?1 and state in ({})", from.join(", "));
        let changed = self.db.lock().unwrap().execute(&sql, params![id, next.name(), now() as i64, detail])?;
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
        let id = store.list().unwrap()[0].id;

        // Eight windows at once: one gets it.
        let won = std::thread::scope(|s| {
            let tries: Vec<_> = (0..8).map(|_| s.spawn(|| Proposals::open(&path).unwrap().advance(id, State::Approved, None).unwrap())).collect();
            tries.into_iter().map(|t| t.join().unwrap()).filter(|won| *won).count()
        });
        assert_eq!(won, 1);

        drop(store);
        let store = Proposals::open(&path).unwrap();
        store.interrupt_unfinished().unwrap();
        assert_eq!(store.list().unwrap()[0].state, State::Interrupted);
        for next in [State::Approved, State::Declined, State::Opened] {
            assert!(!store.advance(id, next, None).unwrap(), "{next:?}");
        }
        // The window that was running it reports after all.
        assert!(store.advance(id, State::Failed, Some("connection lost")).unwrap());
        assert!(!store.advance(id, State::Approved, None).unwrap());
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
            let id = store.list().unwrap()[0].id;
            assert!(!store.advance(id, State::Succeeded, None).unwrap(), "a result needs an approval");
            assert!(store.advance(id, decision, None).unwrap());
            assert!(!store.advance(id, State::Approved, None).unwrap(), "{decision:?}");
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
            let id = store.list().unwrap()[0].id;
            store.advance(id, State::Declined, None).unwrap();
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
}
