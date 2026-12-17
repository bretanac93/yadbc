//! Changes to table rows, turned into SQL and applied in one transaction.

use crate::RT;
use crate::connections::Session;
use crate::schema::{qualified, quote_ident};

/// A cell value: `None` is NULL.
pub type Value = Option<String>;

/// One row change. `key` holds the primary key columns and their current values.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Update { key: Vec<(String, Value)>, set: Vec<(String, Value)> },
    Delete { key: Vec<(String, Value)> },
    /// Columns left out get their defaults.
    Insert { values: Vec<(String, Value)> },
}

/// Values go in as quoted text: both databases convert a quoted literal to the
/// column's type (Postgres treats it as `unknown`, SQLite applies affinity).
fn literal(v: &Value) -> String {
    match v {
        None => "NULL".into(),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

fn condition(key: &[(String, Value)]) -> String {
    key.iter().map(|(c, v)| format!("{} = {}", quote_ident(c), literal(v))).collect::<Vec<_>>().join(" and ")
}

pub fn change_sql(session: &Session, schema: &str, table: &str, change: &Change) -> String {
    let t = qualified(session, schema, table);
    match change {
        Change::Update { key, set } => {
            let set = set.iter().map(|(c, v)| format!("{} = {}", quote_ident(c), literal(v))).collect::<Vec<_>>().join(", ");
            format!("update {t} set {set} where {}", condition(key))
        }
        Change::Delete { key } => format!("delete from {t} where {}", condition(key)),
        Change::Insert { values } if values.is_empty() => format!("insert into {t} default values"),
        Change::Insert { values } => {
            let cols = values.iter().map(|(c, _)| quote_ident(c)).collect::<Vec<_>>().join(", ");
            let vals = values.iter().map(|(_, v)| literal(v)).collect::<Vec<_>>().join(", ");
            format!("insert into {t} ({cols}) values ({vals})")
        }
    }
}

impl Session {
    /// Runs `statements` in one transaction: all of them, or none if one fails.
    pub async fn apply(&self, statements: Vec<String>) -> Result<(), String> {
        let sql = statements.join(";\n");
        match self {
            // Several statements in one simple query run as a single transaction,
            // and roll back together on error, leaving the connection clean.
            Session::Pg(pg) => {
                let client = pg.client.clone();
                RT.spawn(async move { client.simple_query(&sql).await.map(|_| ()).map_err(crate::pg_err) })
                    .await
                    .map_err(|e| e.to_string())?
            }
            Session::Sqlite(path) => {
                let path = path.clone();
                RT.spawn_blocking(move || -> rusqlite::Result<()> {
                    let mut conn = crate::sqlite_open(&path, false)?;
                    let tx = conn.transaction()?;
                    tx.execute_batch(&sql)?;
                    tx.commit()
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
            }
            Session::Synthetic { .. } => Err("Generated rows can't be edited.".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::collect;

    fn kv(pairs: &[(&str, Option<&str>)]) -> Vec<(String, Value)> {
        pairs.iter().map(|(c, v)| (c.to_string(), v.map(String::from))).collect()
    }

    fn rows(session: &Session, sql: &str) -> Vec<Vec<Option<String>>> {
        let rs = RT.block_on(collect(session.query(sql.into()))).unwrap();
        (0..rs.rows()).map(|r| (0..rs.columns.len()).map(|c| rs.get(r, c).map(String::from)).collect()).collect()
    }

    /// Edits a two-column table with a text key through `session`; `setup` creates it as `t`.
    fn roundtrip(session: &Session, schema: &str, setup: &str) {
        RT.block_on(session.apply(vec![setup.into()])).unwrap();
        let sql = |c: Change| change_sql(session, schema, "t", &c);
        RT.block_on(session.apply(vec![
            sql(Change::Update { key: kv(&[("id", Some("a"))]), set: kv(&[("v", Some("it's 5"))]) }),
            sql(Change::Update { key: kv(&[("id", Some("b"))]), set: kv(&[("n", Some("42")), ("v", None)]) }),
            sql(Change::Delete { key: kv(&[("id", Some("c"))]) }),
            sql(Change::Insert { values: kv(&[("id", Some("d"))]) }),
        ]))
        .unwrap();
        let s = |v: &str| Some(v.to_string());
        let t = format!("{} order by id", qualified(session, schema, "t"));
        assert_eq!(
            rows(session, &format!("select id, n, v from {t}")),
            [vec![s("a"), s("1"), s("it's 5")], vec![s("b"), s("42"), None], vec![s("d"), s("7"), s("dflt")]]
        );
        // One failing statement undoes the others.
        let err = RT.block_on(session.apply(vec![
            sql(Change::Delete { key: kv(&[("id", Some("a"))]) }),
            sql(Change::Insert { values: kv(&[("id", Some("b"))]) }), // duplicate key
        ]));
        assert!(err.is_err());
        assert_eq!(rows(session, &format!("select id from {t}")).len(), 3);
        // The connection is usable afterwards.
        assert_eq!(rows(session, "select 1").len(), 1);
    }

    #[test]
    fn sqlite_changes_apply_in_one_transaction() {
        let dir = std::env::temp_dir().join(format!("yadbc-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path).unwrap();
        let session = Session::Sqlite(path.to_string_lossy().into());
        roundtrip(
            &session,
            "main",
            "create table t (id text primary key, n integer default 7, v text default 'dflt');
             insert into t (id, n, v) values ('a', 1, 'x'), ('b', 2, 'y'), ('c', 3, 'z')",
        );
    }

    #[test]
    fn pg_changes_apply_in_one_transaction() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        roundtrip(
            &session,
            "yadbc_edit",
            "drop schema if exists yadbc_edit cascade; create schema yadbc_edit;
             create table yadbc_edit.t (id text primary key, n int default 7, v text default 'dflt');
             insert into yadbc_edit.t values ('a', 1, 'x'), ('b', 2, 'y'), ('c', 3, 'z')",
        );
    }
}
