//! Changes to table rows, applied in one transaction.

use crate::Session;
use crate::Dialect;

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

/// Values go in as quoted text: the databases convert a quoted literal to the
/// column's type (Postgres treats it as `unknown`, SQLite applies affinity).
pub(crate) fn literal(dialect: Dialect, v: &Value) -> String {
    match v {
        None => "NULL".into(),
        Some(s) => dialect.literal(s),
    }
}

fn condition(dialect: Dialect, key: &[(String, Value)]) -> String {
    key.iter().map(|(c, v)| format!("{} = {}", dialect.ident(c), literal(dialect, v))).collect::<Vec<_>>().join(" and ")
}

impl Session {
    /// Applies `changes` to `schema.table` in one transaction: all of them, or
    /// none if one fails.
    pub async fn save(&self, schema: &str, table: &str, changes: &[Change]) -> Result<(), String> {
        let d = self.dialect();
        self.apply(changes.iter().map(|c| statement(d, schema, table, c)).collect()).await
    }
}

fn statement(d: Dialect, schema: &str, table: &str, change: &Change) -> String {
    let t = d.table(schema, table);
    match change {
        Change::Update { key, set } => {
            let set = set.iter().map(|(c, v)| format!("{} = {}", d.ident(c), literal(d, v))).collect::<Vec<_>>().join(", ");
            format!("update {t} set {set} where {}", condition(d, key))
        }
        Change::Delete { key } => format!("delete from {t} where {}", condition(d, key)),
        Change::Insert { values } if values.is_empty() => format!("insert into {t} default values"),
        Change::Insert { values } => {
            let cols = values.iter().map(|(c, _)| d.ident(c)).collect::<Vec<_>>().join(", ");
            let vals = values.iter().map(|(_, v)| literal(d, v)).collect::<Vec<_>>().join(", ");
            format!("insert into {t} ({cols}) values ({vals})")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::RT;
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
        RT.block_on(session.save(schema, "t", &[
            Change::Update { key: kv(&[("id", Some("a"))]), set: kv(&[("v", Some("it's 5"))]) },
            Change::Update { key: kv(&[("id", Some("b"))]), set: kv(&[("n", Some("42")), ("v", None)]) },
            Change::Delete { key: kv(&[("id", Some("c"))]) },
            Change::Insert { values: kv(&[("id", Some("d"))]) },
        ]))
        .unwrap();
        let s = |v: &str| Some(v.to_string());
        let t = format!("{} order by id", session.dialect().table(schema, "t"));
        assert_eq!(
            rows(session, &format!("select id, n, v from {t}")),
            [vec![s("a"), s("1"), s("it's 5")], vec![s("b"), s("42"), None], vec![s("d"), s("7"), s("dflt")]]
        );
        // One failing statement undoes the others.
        let err = RT.block_on(session.save(schema, "t", &[
            Change::Delete { key: kv(&[("id", Some("a"))]) },
            Change::Insert { values: kv(&[("id", Some("b"))]) }, // duplicate key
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
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        roundtrip(
            &session,
            "main",
            "create table t (id text primary key, n integer default 7, v text default 'dflt');
             insert into t (id, n, v) values ('a', 1, 'x'), ('b', 2, 'y'), ('c', 3, 'z')",
        );
    }

    #[test]
    fn mysql_changes_apply_in_one_transaction() {
        let Some(my) = crate::tests::mysql() else { return };
        roundtrip(
            &Session::Mysql(my),
            "yadbc_edit",
            "drop database if exists yadbc_edit; create database yadbc_edit;
             create table yadbc_edit.t (id varchar(20) primary key, n int default 7, v text default ('dflt'));
             insert into yadbc_edit.t values ('a', 1, 'x'), ('b', 2, 'y'), ('c', 3, 'z')",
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
