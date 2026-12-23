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

/// The `where` that finds the row with this key, or an error if it could find
/// others too: SQLite allows NULL in a key, and any number of rows may share one.
fn condition(dialect: Dialect, key: &[(String, Value)]) -> Result<String, String> {
    let parts = key.iter().map(|(c, v)| match v {
        None => Err(format!("A row whose key column “{c}” is NULL can't be updated or deleted here: other rows may have the same key.")),
        Some(v) => Ok(format!("{} = {}", dialect.ident(c), dialect.literal(v))),
    });
    Ok(parts.collect::<Result<Vec<_>, _>>()?.join(" and "))
}

impl Session {
    /// The statements [`Session::save`] runs for `changes`, in order, to show before saving.
    ///
    /// # Errors
    /// If a row to update or delete has NULL in its key.
    pub fn statements(&self, schema: &str, table: &str, changes: &[Change]) -> Result<Vec<String>, String> {
        let d = self.dialect();
        changes.iter().map(|c| statement(d, schema, table, c)).collect()
    }

    /// Applies `changes` to `schema.table` in one transaction: all of them, or
    /// none if one fails.
    pub async fn save(&self, schema: &str, table: &str, changes: &[Change]) -> Result<(), String> {
        self.apply(self.statements(schema, table, changes)?).await
    }
}

fn statement(d: Dialect, schema: &str, table: &str, change: &Change) -> Result<String, String> {
    let t = d.table(schema, table);
    Ok(match change {
        Change::Update { key, set } => {
            let set = set.iter().map(|(c, v)| format!("{} = {}", d.ident(c), literal(d, v))).collect::<Vec<_>>().join(", ");
            format!("update {t} set {set} where {}", condition(d, key)?)
        }
        Change::Delete { key } => format!("delete from {t} where {}", condition(d, key)?),
        Change::Insert { values } if values.is_empty() => format!("insert into {t} {}", d.default_row),
        Change::Insert { values } => {
            let cols = values.iter().map(|(c, _)| d.ident(c)).collect::<Vec<_>>().join(", ");
            let vals = values.iter().map(|(_, v)| literal(d, v)).collect::<Vec<_>>().join(", ");
            format!("insert into {t} ({cols}) values ({vals})")
        }
    })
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

    /// Mixed edits to a table with a composite key and names that need quoting:
    /// the statements shown, and what saving them leaves.
    /// `table` is its name as the database spells it, with backticks for quotes.
    fn quoted_names_and_composite_key(session: &Session, schema: &str, table: &str) {
        let d = session.dialect();
        let (t, a, b, v) = (d.table(schema, "odd 't"), d.ident("key a"), d.ident("select"), d.ident("it's"));
        RT.block_on(session.apply(vec![
            format!("create table {t} ({a} varchar(20) not null, {b} int not null default 9, {v} varchar(20) default 'dflt', primary key ({a}, {b}))"),
            format!("insert into {t} values ('x', 1, 'one'), ('x', 2, 'two'), ('y', 1, 'three')"),
        ]))
        .unwrap();
        let changes = [
            Change::Delete { key: kv(&[("key a", Some("x")), ("select", Some("1"))]) },
            Change::Update { key: kv(&[("key a", Some("x")), ("select", Some("2"))]), set: kv(&[("it's", None)]) },
            Change::Update { key: kv(&[("key a", Some("y")), ("select", Some("1"))]), set: kv(&[("key a", Some(r"o'\z")), ("it's", Some(""))]) },
            // The deleted row's key again, then a row with a default and one left NULL.
            Change::Insert { values: kv(&[("key a", Some("x")), ("select", Some("1"))]) },
            Change::Insert { values: kv(&[("key a", Some("z")), ("it's", None)]) },
        ];
        let q = d.quote;
        let slash = if d.backslash_escapes { r"\\" } else { r"\" };
        let expected = [
            "delete from TABLE where `key a` = 'x' and `select` = '1'".to_string(),
            "update TABLE set `it's` = NULL where `key a` = 'x' and `select` = '2'".into(),
            format!("update TABLE set `key a` = 'o''{slash}z', `it's` = '' where `key a` = 'y' and `select` = '1'"),
            "insert into TABLE (`key a`, `select`) values ('x', '1')".into(),
            "insert into TABLE (`key a`, `it's`) values ('z', NULL)".into(),
        ]
        .map(|s| s.replace("TABLE", table).replace('`', &q.to_string()));
        assert_eq!(session.statements(schema, "odd 't", &changes).unwrap(), expected);
        RT.block_on(session.save(schema, "odd 't", &changes)).unwrap();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(
            rows(session, &format!("select {a}, {b}, {v} from {t} order by {a}, {b}")),
            [
                vec![s(r"o'\z"), s("1"), s("")],
                vec![s("x"), s("1"), s("dflt")],
                vec![s("x"), s("2"), None],
                vec![s("z"), s("9"), None],
            ]
        );
    }

    /// A new row with nothing filled in gets every column's default. `id` is
    /// the definition of a generated key.
    fn all_default_row(session: &Session, schema: &str, id: &str) {
        let t = session.dialect().table(schema, "defaults");
        RT.block_on(session.apply(vec![format!("create table {t} (id {id}, n int default 7, v varchar(20))")])).unwrap();
        RT.block_on(session.save(schema, "defaults", &[Change::Insert { values: vec![] }, Change::Insert { values: vec![] }])).unwrap();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(rows(session, &format!("select id, n, v from {t} order by id")), [vec![s("1"), s("7"), None], vec![s("2"), s("7"), None]]);
    }

    /// SQLite takes any number of rows with the same key if part of it is NULL,
    /// so changing one could change them all.
    #[test]
    fn sqlite_refuses_to_change_a_row_with_null_in_its_key() {
        let dir = std::env::temp_dir().join(format!("yadbc-edit-null-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("create table t (a text, b text, v text, primary key (a, b)); insert into t values ('x', null, 'one'), ('x', null, 'two')")
            .unwrap();
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let key = kv(&[("a", Some("x")), ("b", None)]);
        let insert = Change::Insert { values: key.clone() };
        for change in [Change::Delete { key: key.clone() }, Change::Update { key: key.clone(), set: kv(&[("v", Some("new"))]) }] {
            let changes = [insert.clone(), change];
            let error = session.statements("main", "t", &changes).unwrap_err();
            assert!(error.contains("“b” is NULL"), "{error}");
            assert_eq!(RT.block_on(session.save("main", "t", &changes)).unwrap_err(), error);
        }
        let s = |v: &str| Some(v.to_string());
        assert_eq!(rows(&session, "select v from t order by v"), [[s("one")], [s("two")]], "nothing was sent");
        RT.block_on(session.save("main", "t", &[insert])).unwrap();
        assert_eq!(rows(&session, "select count(*) from t where b is null"), [[s("3")]]);
    }

    #[test]
    fn sqlite_edits_never_go_to_a_temporary_table_of_the_same_name() {
        let path = std::env::temp_dir().join(format!("yadbc-edit-temp-{}.db", std::process::id()));
        std::fs::write(&path, "").unwrap();
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let made = "(id integer primary key, v text)";
        rows(&session, &format!("create table t {made}; insert into t values (1, 'saved'); create temp table t {made}; insert into temp.t values (1, 'temporary'); select 1"));
        RT.block_on(session.save("main", "t", &[Change::Update { key: kv(&[("id", Some("1"))]), set: kv(&[("v", Some("new"))]) }])).unwrap();
        let s = |v: &str| Some(v.to_string());
        assert_eq!(rows(&session, "select v from main.t"), [[s("new")]]);
        assert_eq!(rows(&session, "select v from temp.t"), [[s("temporary")]]);
        let shown = crate::schema::Browse::new("main", "t").query(&session);
        assert_eq!(rows(&session, &shown), [[s("1"), s("new")]], "nor are its rows shown");
        rows(&session, "drop table temp.t; create temp table t (other text); select 1");
        let columns = RT.block_on(crate::structure::structure(&session, "main", "t")).unwrap().columns;
        assert_eq!(columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "v"], "nor its columns");
        assert_eq!(RT.block_on(session.schema()).unwrap()[0].tables[0].columns.len(), 2);
        drop(session);
        let _ = std::fs::remove_file(&path);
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
        quoted_names_and_composite_key(&session, "main", "`main`.`odd 't`");
        all_default_row(&session, "main", "integer primary key");
    }

    #[test]
    fn mysql_changes_apply_in_one_transaction() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        roundtrip(
            &session,
            "yadbc_edit",
            "drop database if exists yadbc_edit; create database yadbc_edit;
             create table yadbc_edit.t (id varchar(20) primary key, n int default 7, v text default ('dflt'));
             insert into yadbc_edit.t values ('a', 1, 'x'), ('b', 2, 'y'), ('c', 3, 'z')",
        );
        quoted_names_and_composite_key(&session, "yadbc_edit", "`yadbc_edit`.`odd 't`");
        all_default_row(&session, "yadbc_edit", "int auto_increment primary key");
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
        quoted_names_and_composite_key(&session, "yadbc_edit", "`yadbc_edit`.`odd 't`");
        all_default_row(&session, "yadbc_edit", "serial primary key");
    }
}
