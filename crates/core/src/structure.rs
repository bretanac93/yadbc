//! One table's structure, in full: columns with defaults and comments,
//! constraints, indexes, triggers, and the SQL that creates it all. Loaded on
//! demand, unlike the sidebar's [`crate::schema`] overview.

use crate::Session;
use crate::drivers::{mysql, pg, sqlite};
use crate::schema::{Object, collect};

#[derive(Debug, Default, PartialEq)]
pub struct Structure {
    /// "table", "view", "materialized view"…
    pub kind: String,
    pub comment: Option<String>,
    pub columns: Vec<Column>,
    /// Primary key, unique, check, foreign key: `detail` is the kind,
    /// `definition` the constraint as SQL ("PRIMARY KEY (id)").
    pub constraints: Vec<Object>,
    /// `detail` is "unique" or empty; `definition` the `create index`.
    pub indexes: Vec<Object>,
    pub triggers: Vec<Object>,
    /// The statement that creates the table or view alone, without its indexes,
    /// triggers and comments where those are statements of their own.
    pub create: String,
    /// The statements that create the table and everything above.
    pub ddl: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    /// The default expression, or how the value is generated.
    pub default: Option<String>,
    pub comment: Option<String>,
}

/// The structure of `schema.table`. Awaitable from any executor.
pub async fn structure(session: &Session, schema: &str, table: &str) -> Result<Structure, String> {
    match session {
        Session::Pg(_) => pg::structure::structure(session, schema, table).await,
        Session::Mysql(_) => mysql::structure::structure(session, schema, table).await,
        Session::Sqlite(_) => sqlite::structure::structure(session, table).await,
        Session::Synthetic { .. } => Err("Generated rows have no table.".into()),
    }
}

/// Every row of `sql`'s result, NULL as `None`.
pub(crate) async fn rows(session: &Session, sql: String) -> Result<Vec<Vec<Option<String>>>, String> {
    let rs = collect(session.query(sql)).await?;
    Ok((0..rs.rows()).map(|r| (0..rs.columns.len()).map(|c| rs.get(r, c).map(String::from)).collect()).collect())
}

pub(crate) fn text(row: &[Option<String>], i: usize) -> String {
    row.get(i).cloned().flatten().unwrap_or_default()
}

pub(crate) fn flag(row: &[Option<String>], i: usize) -> bool {
    matches!(row.get(i).cloned().flatten().as_deref(), Some("1" | "t" | "true"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::RT;

    #[test]
    fn sqlite_structure() {
        let dir = std::env::temp_dir().join(format!("yadbc-structure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "create table users (id integer primary key, email text not null unique);
                 create table orders (id integer primary key, user_id int references users(id),
                                      total real default 0 check (total >= 0));
                 create index orders_user on orders(user_id);
                 create trigger orders_touch after insert on orders begin select 1; end;",
            )
            .unwrap();
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let s = RT.block_on(structure(&session, "main", "orders")).unwrap();
        assert_eq!(s.kind, "table");
        let total = &s.columns[2];
        assert_eq!((total.name.as_str(), total.default.as_deref(), total.nullable), ("total", Some("0"), true));
        assert!(s.columns[0].primary_key);
        let defs: Vec<&str> = s.constraints.iter().map(|c| c.definition.as_str()).collect();
        assert_eq!(defs, ["PRIMARY KEY (\"id\")", "FOREIGN KEY (\"user_id\") REFERENCES \"users\"(\"id\")"]);
        assert_eq!(s.indexes[0].name, "orders_user");
        assert_eq!(s.triggers[0].name, "orders_touch");
        assert!(s.ddl.starts_with("CREATE TABLE orders") || s.ddl.starts_with("create table orders"), "{}", s.ddl);
        assert!(s.ddl.to_lowercase().contains("create index orders_user on orders(user_id);"), "{}", s.ddl);
        RT.block_on(session.apply(vec!["create table notes (order_id references orders, \"it's\" int references users(id))".into()])).unwrap();
        let notes = RT.block_on(structure(&session, "main", "notes")).unwrap();
        let mut defs: Vec<&str> = notes.constraints.iter().map(|c| c.definition.as_str()).collect();
        defs.sort_unstable();
        assert_eq!(defs, ["FOREIGN KEY (\"it's\") REFERENCES \"users\"(\"id\")", "FOREIGN KEY (\"order_id\") REFERENCES \"orders\""]);
        let users = RT.block_on(structure(&session, "main", "users")).unwrap();
        assert_eq!((users.indexes[0].detail.as_str(), users.indexes[0].definition.as_str()), ("unique", "-- made by SQLite for a unique constraint"));
        assert!(RT.block_on(structure(&session, "main", "nope")).is_err());
    }

    /// YADBC_TEST_MYSQL: the DDL recreates the table as it was.
    #[test]
    fn mysql_structure_round_trips() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        let run = |sql: &str| RT.block_on(session.apply(vec![sql.into()])).unwrap();
        run("drop database if exists yadbc_s");
        run("create database yadbc_s;
             create table yadbc_s.users (id bigint auto_increment primary key, email varchar(200) not null unique);
             create table yadbc_s.`Orders` (
               id int auto_increment primary key,
               user_id bigint,
               total decimal(10, 2) not null default 0 check (total >= 0),
               doubled decimal(12, 2) generated always as (total * 2) stored,
               note text comment 'free text',
               foreign key (user_id) references yadbc_s.users(id) on delete cascade
             ) comment 'it''s orders';
             create index orders_user on yadbc_s.`Orders` (user_id, note(10));
             create trigger yadbc_s.orders_touch before update on yadbc_s.`Orders` for each row set new.note = coalesce(new.note, '')");
        let before = RT.block_on(structure(&session, "yadbc_s", "Orders")).unwrap();
        assert_eq!(before.kind, "table");
        assert_eq!(before.comment.as_deref(), Some("it's orders"));
        let kinds: Vec<&str> = before.constraints.iter().map(|c| c.detail.as_str()).collect();
        assert_eq!(kinds, ["primary key", "foreign key", "check"]);
        assert!(before.constraints[1].definition.starts_with("FOREIGN KEY (user_id) REFERENCES users(id)"), "{:?}", before.constraints);
        assert_eq!(before.columns[0].default.as_deref(), Some("auto_increment"));
        assert_eq!(before.columns[2].default.as_deref(), Some("'0.00'"));
        assert_eq!(before.columns[3].default.as_deref(), Some("generated always as ((`total` * 2)) stored"));
        assert_eq!(before.columns[4].comment.as_deref(), Some("free text"));
        assert_eq!(before.triggers[0].name, "orders_touch");
        assert!(before.ddl.starts_with("CREATE TABLE `yadbc_s`.`Orders`"), "{}", before.ddl);

        run("drop table yadbc_s.`Orders`");
        run(&before.ddl);
        let after = RT.block_on(structure(&session, "yadbc_s", "Orders")).unwrap();
        assert_eq!(after, before, "DDL:\n{}", before.ddl);
        run("drop database yadbc_s");
    }

    #[test]
    fn pg_structure_round_trips() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        let run = |sql: &str| RT.block_on(session.apply(vec![sql.into()])).unwrap();
        run("drop schema if exists yadbc_s cascade");
        run("create schema yadbc_s;
             create table yadbc_s.users (id bigint generated always as identity primary key, email text not null unique);
             create function yadbc_s.touch() returns trigger language plpgsql as $$ begin return new; end $$;
             create table yadbc_s.\"Orders\" (
               id serial primary key,
               user_id bigint references yadbc_s.users(id) on delete cascade,
               total numeric(10, 2) not null default 0 check (total >= 0),
               doubled numeric generated always as (total * 2) stored,
               note text);
             create index orders_user on yadbc_s.\"Orders\" (user_id) where note is null;
             create trigger orders_touch before update on yadbc_s.\"Orders\" for each row execute function yadbc_s.touch();
             comment on table yadbc_s.\"Orders\" is 'it''s orders';
             comment on column yadbc_s.\"Orders\".note is 'free text'");
        let before = RT.block_on(structure(&session, "yadbc_s", "Orders")).unwrap();
        assert_eq!(before.kind, "table");
        assert_eq!(before.comment.as_deref(), Some("it's orders"));
        let kinds: Vec<&str> = before.constraints.iter().map(|c| c.detail.as_str()).collect();
        assert_eq!(kinds, ["primary key", "foreign key", "check"]);
        let doubled = &before.columns[3];
        assert_eq!(doubled.default.as_deref(), Some("generated always as ((total * (2)::numeric)) stored"));
        assert_eq!(before.columns[4].comment.as_deref(), Some("free text"));
        // "Orders_pkey" sorts before "orders_user".
        assert_eq!(before.indexes.iter().map(|i| i.detail.as_str()).collect::<Vec<_>>(), ["unique (constraint)", ""]);

        // The sequence `serial` made goes with the table; make it again so the default works.
        run("drop table yadbc_s.\"Orders\"; create sequence yadbc_s.\"Orders_id_seq\"");
        run(&before.ddl);
        let after = RT.block_on(structure(&session, "yadbc_s", "Orders")).unwrap();
        assert_eq!(after, before, "DDL:\n{}", before.ddl);

        run("create materialized view yadbc_s.totals as select 1 as n; comment on materialized view yadbc_s.totals is 'sums'");
        let before = RT.block_on(structure(&session, "yadbc_s", "totals")).unwrap();
        run("drop materialized view yadbc_s.totals");
        run(&before.ddl);
        assert_eq!(RT.block_on(structure(&session, "yadbc_s", "totals")).unwrap(), before);
        run("drop schema yadbc_s cascade");
    }
}
