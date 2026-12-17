//! What's in a database: schemas, tables and views, and their columns.

use crate::connections::Session;
use crate::{Event, Query, ResultSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub name: String,
    pub tables: Vec<Table>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub name: String,
    pub kind: TableKind,
    pub columns: Vec<Column>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    Table,
    View,
    MaterializedView,
    ForeignTable,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub primary_key: bool,
}

/// One row per column (or per table with no columns), sorted by schema (those on
/// the session's search_path first, in its order), then table, then column position. Every value is text: `kind` is one of
/// table/view/matview/foreign, booleans are 1/0.
// ponytail: loads every column of every table in one query; fine up to tens of
// thousands of tables. Load columns per table on expand if that gets slow.
const PG: &str = "
select n.nspname, c.relname,
       case c.relkind when 'v' then 'view' when 'm' then 'matview' when 'f' then 'foreign' else 'table' end,
       a.attname, format_type(a.atttypid, a.atttypmod),
       (not a.attnotnull)::int,
       (pk.indkey is not null)::int
from pg_class c
join pg_namespace n on n.oid = c.relnamespace
left join pg_attribute a on a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped
left join pg_index pk on pk.indrelid = c.oid and pk.indisprimary and a.attnum = any(pk.indkey)
where c.relkind in ('r', 'p', 'v', 'm', 'f')
  and not c.relispartition
  and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
order by array_position(current_schemas(false), n.nspname) nulls last, n.nspname, c.relname, a.attnum";

const SQLITE: &str = "
select 'main', m.name, m.type, p.name, p.type, not p.\"notnull\", p.pk > 0
from sqlite_master m
left join pragma_table_info(m.name) p
where m.type in ('table', 'view') and m.name not like 'sqlite\\_%' escape '\\'
order by m.name, p.cid";

impl Session {
    /// Reads the database's tables and columns. Awaitable from any executor.
    pub async fn schema(&self) -> Result<Vec<Schema>, String> {
        let sql = match self {
            Session::Pg(_) => PG,
            Session::Sqlite(_) => SQLITE,
            Session::Synthetic { .. } => return Ok(vec![]),
        };
        Ok(build(&collect(self.query(sql.to_string())).await?))
    }
}

/// Runs a query to the end and keeps every row.
pub async fn collect(query: Query) -> Result<ResultSet, String> {
    let mut rs = ResultSet::default();
    while let Ok(ev) = query.events.recv().await {
        match ev {
            Event::Columns(cols) => rs = ResultSet::new(cols),
            Event::Rows(chunk) => rs.append(chunk),
            Event::Done { .. } => return Ok(rs),
            Event::Error { message, .. } => return Err(message),
            Event::Canceled => return Err("canceled".into()),
        }
    }
    Err("query ended without a result".into())
}

fn build(rs: &ResultSet) -> Vec<Schema> {
    let mut schemas: Vec<Schema> = vec![];
    for r in 0..rs.rows() {
        let text = |c| rs.get(r, c).unwrap_or_default();
        let (schema, table) = (text(0), text(1));
        if schemas.last().is_none_or(|s| s.name != schema) {
            schemas.push(Schema { name: schema.into(), tables: vec![] });
        }
        let tables = &mut schemas.last_mut().unwrap().tables;
        if tables.last().is_none_or(|t| t.name != table) {
            let kind = match text(2) {
                "view" => TableKind::View,
                "matview" => TableKind::MaterializedView,
                "foreign" => TableKind::ForeignTable,
                _ => TableKind::Table,
            };
            tables.push(Table { name: table.into(), kind, columns: vec![] });
        }
        // NULL column name: the left join found a table with no columns.
        if let Some(name) = rs.get(r, 3) {
            tables.last_mut().unwrap().columns.push(Column {
                name: name.into(),
                data_type: text(4).into(),
                nullable: text(5) == "1",
                primary_key: text(6) == "1",
            });
        }
    }
    schemas
}

/// `"name"` with inner quotes doubled; valid in both Postgres and SQLite.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `"schema"."table"`, or just `"table"` on SQLite, whose only schema here is "main".
pub fn qualified(session: &Session, schema: &str, table: &str) -> String {
    match session {
        Session::Sqlite(_) => quote_ident(table),
        _ => format!("{}.{}", quote_ident(schema), quote_ident(table)),
    }
}

/// One page of a table's rows, optionally filtered and sorted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Browse {
    pub schema: String,
    pub table: String,
    /// A WHERE condition as typed by the user, or empty.
    pub filter: String,
    /// Column name, and whether descending.
    pub order: Option<(String, bool)>,
    /// 0-based.
    pub page: usize,
}

impl Browse {
    pub const PAGE_ROWS: usize = 1000;

    pub fn new(schema: &str, table: &str) -> Self {
        Self { schema: schema.into(), table: table.into(), ..Default::default() }
    }

    pub fn sql(&self, session: &Session) -> String {
        let mut sql = format!("select * from {}", qualified(session, &self.schema, &self.table));
        let filter = self.filter.trim().trim_end_matches(';');
        if !filter.is_empty() {
            // On its own line so a trailing `--` comment in the filter can't eat the rest.
            sql += &format!("\nwhere {filter}\n");
        }
        let sep = if sql.ends_with('\n') { "" } else { " " };
        if let Some((col, desc)) = &self.order {
            sql += &format!("{sep}order by {}{}", quote_ident(col), if *desc { " desc" } else { "" });
        }
        let sep = if sql.ends_with('\n') { "" } else { " " };
        sql += &format!("{sep}limit {}", Self::PAGE_ROWS);
        if self.page > 0 {
            sql += &format!(" offset {}", self.page * Self::PAGE_ROWS);
        }
        sql
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RT;

    fn col(name: &str, data_type: &str, nullable: bool, primary_key: bool) -> Column {
        Column { name: name.into(), data_type: data_type.into(), nullable, primary_key }
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_ident(r#"we"ird"#), r#""we""ird""#);
    }

    #[test]
    fn sqlite_schema() {
        let dir = std::env::temp_dir().join(format!("yadbc-schema-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.db");
        let _ = std::fs::remove_file(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "create table users (id integer primary key, email text not null, bio text);
             create table \"we\"\"ird\" (x);
             create view active as select id from users;",
        )
        .unwrap();
        drop(conn);
        let session = Session::Sqlite(path.to_string_lossy().into());
        let schemas = RT.block_on(session.schema()).unwrap();
        assert_eq!(schemas.len(), 1);
        let tables = &schemas[0].tables;
        let names: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        assert_eq!(names, [("active", TableKind::View), ("users", TableKind::Table), ("we\"ird", TableKind::Table)]);
        assert_eq!(
            tables[1].columns,
            [col("id", "INTEGER", true, true), col("email", "TEXT", false, false), col("bio", "TEXT", true, false)]
        );
        // The generated SELECT works on the oddly named table.
        let mut b = Browse::new("main", "we\"ird");
        RT.block_on(collect(session.query(b.sql(&session)))).unwrap();
        b = Browse { filter: "id > 0 -- comment".into(), order: Some(("id".into(), true)), page: 2, ..Browse::new("main", "users") };
        assert_eq!(b.sql(&session), "select * from \"users\"\nwhere id > 0 -- comment\norder by \"id\" desc limit 1000 offset 2000");
        RT.block_on(collect(session.query(b.sql(&session)))).unwrap();
    }

    #[test]
    fn pg_schema() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        let setup = "drop schema if exists yadbc_t cascade;
            create schema yadbc_t;
            create table yadbc_t.orders (id bigint, line int, note varchar(20), primary key (id, line));
            create table yadbc_t.empty ();
            create materialized view yadbc_t.totals as select id, count(*) from yadbc_t.orders group by id;
            create table yadbc_t.parted (d date) partition by range (d);
            create table yadbc_t.parted_2026 partition of yadbc_t.parted for values from ('2026-01-01') to ('2027-01-01');";
        RT.block_on(collect(session.query(setup.into()))).unwrap();
        let schemas = RT.block_on(session.schema()).unwrap();
        let s = schemas.iter().find(|s| s.name == "yadbc_t").expect("schema listed");
        let names: Vec<_> = s.tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        // The partition is left out; its parent stands for it.
        assert_eq!(
            names,
            [("empty", TableKind::Table), ("orders", TableKind::Table), ("parted", TableKind::Table), ("totals", TableKind::MaterializedView)]
        );
        assert!(s.tables[0].columns.is_empty());
        assert_eq!(
            s.tables[1].columns,
            [
                col("id", "bigint", false, true),
                col("line", "integer", false, true),
                col("note", "character varying(20)", true, false)
            ]
        );
        assert!(!schemas.iter().any(|s| s.name == "pg_catalog" || s.name == "information_schema"));
        RT.block_on(collect(session.query("drop schema yadbc_t cascade".into()))).unwrap();
    }
}
