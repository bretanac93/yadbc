//! Checking a statement as it's typed: the database prepares it, which parses
//! it and resolves its names and types, without running it.

use crate::Session;

/// Statements that can be prepared. Others (create, alter…) are checked
/// only when run: Postgres can't prepare them.
const PREPARABLE: [&str; 8] = ["select", "insert", "update", "delete", "with", "values", "table", "merge"];

/// What the database found wrong with a statement.
#[derive(Debug, PartialEq)]
pub struct CheckError {
    pub message: String,
    /// The byte offset in the statement it points at, when it says.
    pub at: Option<usize>,
    /// It names a table, column or schema that doesn't exist: maybe one the
    /// script creates before this statement runs. Each driver knows its codes.
    pub missing: bool,
}

/// Checks one statement. Awaitable from any executor.
pub async fn check(session: &Session, sql: &str) -> Result<(), CheckError> {
    let first = sql.split(|c: char| !c.is_alphanumeric() && c != '_').find(|w| !w.is_empty()).unwrap_or("");
    if !PREPARABLE.iter().any(|w| first.eq_ignore_ascii_case(w)) {
        return Ok(());
    }
    let result = match session {
        Session::Pg(pg) => pg.check(sql.to_string()).await,
        Session::Sqlite { path, .. } => crate::drivers::sqlite::check(path.clone(), sql.to_string()).await,
        Session::Mysql(my) => my.check(sql.to_string()).await,
        Session::Synthetic { .. } => Ok(()),
    };
    result.map_err(|e| CheckError { at: e.at.or_else(|| named(&e.message, sql)), ..e })
}

/// Where the object an error names ("no such column: nme") is in `sql`, for
/// errors that don't say.
fn named(message: &str, sql: &str) -> Option<usize> {
    find_name(message.rsplit(": ").next()?.trim().trim_matches('"'), sql)
}

/// Where `name` first appears in `sql` as a whole word.
pub(crate) fn find_name(name: &str, sql: &str) -> Option<usize> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    if name.is_empty() || !name.chars().all(word) {
        return None;
    }
    sql.match_indices(name).map(|(i, _)| i).find(|&i| {
        !sql[..i].ends_with(word) && !sql[i + name.len()..].starts_with(word)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::RT;

    fn checks(session: &Session) {
        let check = |sql: &str| RT.block_on(check(session, sql));
        assert_eq!(check("select a from yadbc_check where a > 1"), Ok(()));
        let e = check("select nope from yadbc_check").unwrap_err();
        assert!(e.message.contains("nope"), "{e:?}");
        assert_eq!((e.at, e.missing), (Some(7), true), "{e:?}");
        let e = check("select a frm yadbc_check").unwrap_err();
        assert_eq!((e.at, e.missing), (Some(13), false), "the word after the typo: {e:?}");
        assert!(check("insert into missing values (1)").unwrap_err().missing);
        // SQLite gives no offset for this one; the name is found instead.
        let e = check("update yadbc_check set aa = 1").unwrap_err();
        assert_eq!((e.at, e.missing), (Some(23), true), "{e:?}");
        assert!(!e.message.contains("update"), "just the message: {e:?}");
        // Not run: the row isn't there after.
        assert_eq!(check("insert into yadbc_check values (5)"), Ok(()));
        // Not preparable: left for the run.
        assert_eq!(check("create table yadbc_check (a int)"), Ok(()));
        assert_eq!(RT.block_on(crate::schema::collect(session.query("select count(*) from yadbc_check".into()))).unwrap().get(0, 0), Some("0"));
    }

    #[test]
    fn sqlite_checks() {
        let dir = std::env::temp_dir().join(format!("yadbc-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap().execute_batch("create table yadbc_check (a int)").unwrap();
        checks(&Session::Sqlite { path: path.to_string_lossy().into(), read_only: false });
    }

    /// YADBC_TEST_MYSQL.
    #[test]
    fn mysql_checks() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        RT.block_on(session.apply(vec!["drop table if exists yadbc_check".into(), "create table yadbc_check (a int)".into()])).unwrap();
        checks(&session);
        RT.block_on(session.apply(vec!["drop table yadbc_check".into()])).unwrap();
    }

    /// YADBC_TEST_PG.
    #[test]
    fn pg_checks() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        RT.block_on(session.apply(vec!["drop table if exists yadbc_check".into(), "create table yadbc_check (a int)".into()])).unwrap();
        checks(&session);
        RT.block_on(session.apply(vec!["drop table yadbc_check".into()])).unwrap();
    }
}
