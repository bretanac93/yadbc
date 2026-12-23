//! What AI agents may do on each saved connection.

use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};

use crate::connections::{self, Connection};
use crate::settings::{self, Guard};

/// What agents may do on a connection, from least to most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    /// Agents can't use the connection or learn that it exists.
    Disabled,
    /// Agents see its tables; all SQL goes to the scratchpad for the person to run.
    Scratchpad,
    /// Reads run too, in a read-only transaction.
    ReadOnly,
    /// Anything runs, writes included.
    ReadWrite,
}

impl Access {
    pub const ALL: [Access; 4] = [Access::Disabled, Access::Scratchpad, Access::ReadOnly, Access::ReadWrite];

    pub fn label(self) -> &'static str {
        match self {
            Access::Disabled => "Disabled",
            Access::Scratchpad => "Scratchpad only",
            Access::ReadOnly => "Read only",
            Access::ReadWrite => "Read and write",
        }
    }

    /// Reads a connection's own value. One this version doesn't know shuts
    /// agents out: failing instead would make every connection unreadable.
    pub(crate) fn read<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Self>, D::Error> {
        let value = toml::Value::deserialize(d)?;
        Ok(Some(value.try_into().unwrap_or(Access::Disabled)))
    }
}

impl From<Guard> for Access {
    fn from(guard: Guard) -> Self {
        match guard {
            Guard::Strict => Access::Scratchpad,
            Guard::Reads => Access::ReadOnly,
            Guard::Off => Access::ReadWrite,
        }
    }
}

/// What agents may do on `connection`: its own value if it has one, whether
/// that is more or less than the global setting, else the global setting.
/// A read-only connection never allows writes.
pub fn resolve(global: Guard, connection: &Connection) -> Access {
    effective(global, connection.agents, connection.read_only)
}

/// Applies the same limits to a draft before it has a valid connection.
pub fn effective(global: Guard, agents: Option<Access>, read_only: bool) -> Access {
    let access = agents.unwrap_or(global.into());
    if read_only { access.min(Access::ReadOnly) } else { access }
}

/// Every saved connection and what agents may do on it, as the files say now.
/// Blocking: call off the UI thread.
///
/// # Errors
/// When the connections file is missing or can't be read. That says nothing
/// about any connection: give no access, and forget nothing.
pub fn saved(connections: &Path, settings: &Path) -> Result<Vec<(Connection, Access)>, String> {
    let global = settings::load(settings).agents;
    let saved = connections::load_existing(connections)?.ok_or_else(|| format!("{}: no such file", connections.display()))?;
    Ok(saved.connections.into_iter().map(|c| {
        let access = resolve(global, &c);
        (c, access)
    }).collect())
}

/// The saved connection `id` and what agents may do on it, as the files say
/// now; `None` if it was deleted. Blocking: call off the UI thread.
///
/// # Errors
/// As [`saved`]. Treat that as no access.
pub fn current(connections: &Path, settings: &Path, id: &str) -> Result<Option<(Connection, Access)>, String> {
    Ok(saved(connections, settings)?.into_iter().find(|(c, _)| c.id == id))
}

/// What agents may still do on `target`, allowed `access` before a wait,
/// given what [`current`] says after it. `None`: nothing, as it was deleted,
/// closed to agents, changed to point elsewhere, or can't be checked.
pub fn recheck(target: &Connection, access: Access, now: &Result<Option<(Connection, Access)>, String>) -> Option<Access> {
    match now {
        Ok(Some((saved, now))) if *now > Access::Disabled && target.same_target(saved) => Some(access.min(*now)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connections::Kind;

    #[test]
    fn a_connection_overrides_the_setting_and_read_only_caps_both() {
        use Access::*;
        let table = [
            // global, the connection's own, on a writable connection, on a read-only one
            (Guard::Strict, None, Scratchpad, Scratchpad),
            (Guard::Reads, None, ReadOnly, ReadOnly),
            (Guard::Off, None, ReadWrite, ReadOnly),
            (Guard::Strict, Some(Disabled), Disabled, Disabled),
            (Guard::Reads, Some(Disabled), Disabled, Disabled),
            (Guard::Off, Some(Disabled), Disabled, Disabled),
            (Guard::Strict, Some(Scratchpad), Scratchpad, Scratchpad),
            (Guard::Reads, Some(Scratchpad), Scratchpad, Scratchpad),
            (Guard::Off, Some(Scratchpad), Scratchpad, Scratchpad),
            (Guard::Strict, Some(ReadOnly), ReadOnly, ReadOnly),
            (Guard::Reads, Some(ReadOnly), ReadOnly, ReadOnly),
            (Guard::Off, Some(ReadOnly), ReadOnly, ReadOnly),
            (Guard::Strict, Some(ReadWrite), ReadWrite, ReadOnly),
            (Guard::Reads, Some(ReadWrite), ReadWrite, ReadOnly),
            (Guard::Off, Some(ReadWrite), ReadWrite, ReadOnly),
        ];
        let mut conn = Connection::new("x".into(), Kind::Sqlite { path: "/x.db".into() });
        for (global, own, writable, read_only) in table {
            conn.agents = own;
            for (flag, expected) in [(false, writable), (true, read_only)] {
                conn.read_only = flag;
                assert_eq!(resolve(global, &conn), expected, "{global:?}, {own:?}, read-only: {flag}");
            }
        }
    }

    #[test]
    fn current_follows_the_files() {
        let dir = std::env::temp_dir().join(format!("yadbc-access-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (conns, prefs) = (dir.join("connections.toml"), dir.join("settings.toml"));
        let now = |id: &str| current(&conns, &prefs, id).map(|found| found.map(|(_, access)| access));
        let entry = "[[connection]]\nid = \"1\"\nname = \"x\"\ndriver = \"sqlite\"\npath = \"/x.db\"\n";
        std::fs::write(&conns, entry).unwrap();
        assert_eq!(now("1"), Ok(Some(Access::ReadOnly)), "no settings file: the default");
        std::fs::write(&prefs, "agents = \"off\"\n").unwrap();
        assert_eq!(now("1"), Ok(Some(Access::ReadWrite)));
        std::fs::write(&conns, format!("{entry}agents = \"disabled\"\n")).unwrap();
        assert_eq!(now("1"), Ok(Some(Access::Disabled)));
        assert_eq!(now("2"), Ok(None));
        std::fs::write(&conns, "[[connection]").unwrap();
        assert!(now("1").is_err());
        std::fs::remove_file(&conns).unwrap();
        assert!(now("1").is_err(), "a missing file isn't a deleted connection");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn access_after_a_wait_only_shrinks() {
        use Access::*;
        let conn = Connection::new("x".into(), Kind::Sqlite { path: "/x.db".into() });
        let after = |before, saved: &Connection, now| recheck(&conn, before, &Ok(Some((saved.clone(), now))));
        assert_eq!(after(ReadWrite, &conn, ReadWrite), Some(ReadWrite));
        assert_eq!(after(ReadWrite, &conn, ReadOnly), Some(ReadOnly));
        assert_eq!(after(ReadOnly, &conn, Scratchpad), Some(Scratchpad));
        assert_eq!(after(ReadOnly, &conn, ReadWrite), Some(ReadOnly), "raised meanwhile: from the next call");
        assert_eq!(after(ReadWrite, &conn, Disabled), None);
        let renamed = Connection { name: "y".into(), color: Some("red".into()), agents: Some(ReadWrite), ..conn.clone() };
        assert_eq!(after(ReadWrite, &renamed, ReadWrite), Some(ReadWrite));
        let moved = Connection { kind: Kind::Sqlite { path: "/prod.db".into() }, ..conn.clone() };
        assert_eq!(after(ReadWrite, &moved, ReadWrite), None);
        assert_eq!(after(ReadWrite, &Connection { read_only: true, ..conn.clone() }, ReadOnly), None);
        let masked = Connection { masks: crate::mask::parse("email").unwrap(), ..conn.clone() };
        assert_eq!(after(ReadOnly, &masked, ReadOnly), None, "the session doesn't hide what's now masked");
        assert_eq!(recheck(&conn, ReadWrite, &Ok(None)), None);
        assert_eq!(recheck(&conn, ReadWrite, &Err("unreadable".into())), None);
    }
}
