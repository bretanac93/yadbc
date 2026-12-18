//! What's in a database: schemas, tables and views, and their columns, indexes,
//! foreign keys and triggers; and functions.

use crate::Session;
use crate::{Event, Query, ResultSet};

#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub name: String,
    pub tables: Vec<Table>,
    /// Functions and procedures (Postgres), not those of extensions.
    pub functions: Vec<Object>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub name: String,
    pub kind: TableKind,
    pub columns: Vec<Column>,
    pub indexes: Vec<Object>,
    pub foreign_keys: Vec<Object>,
    pub triggers: Vec<Object>,
}

/// An index, foreign key, trigger or function.
#[derive(Clone, Debug, PartialEq)]
pub struct Object {
    pub name: String,
    /// A short description: an index's columns, a trigger's timing and event, a function's result.
    pub detail: String,
    /// SQL that creates it, to read in full.
    pub definition: String,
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

/// Rows of (schema, table or "" for a function, kind, name, detail, definition).
// ponytail: loads every definition up front, function bodies included; fetch on
// demand if databases with many thousands of functions make this slow.
const PG_OBJECTS: &str = "
select n.nspname, t.relname, 'index', i.relname,
       case when ix.indisunique then 'unique ' else '' end
         || regexp_replace(pg_get_indexdef(ix.indexrelid), '^.*? USING \\w+ ', ''),
       pg_get_indexdef(ix.indexrelid) || ';'
from pg_index ix
join pg_class i on i.oid = ix.indexrelid
join pg_class t on t.oid = ix.indrelid
join pg_namespace n on n.oid = t.relnamespace
where n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
union all
select n.nspname, t.relname, 'foreign key', c.conname,
       replace(regexp_replace(pg_get_constraintdef(c.oid), '^FOREIGN KEY ', ''), ' REFERENCES ', ' → '),
       format('alter table %I.%I add constraint %I %s;', n.nspname, t.relname, c.conname, pg_get_constraintdef(c.oid))
from pg_constraint c
join pg_class t on t.oid = c.conrelid
join pg_namespace n on n.oid = t.relnamespace
where c.contype = 'f' and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
union all
select n.nspname, t.relname, 'trigger', tg.tgname, '', pg_get_triggerdef(tg.oid, true) || ';'
from pg_trigger tg
join pg_class t on t.oid = tg.tgrelid
join pg_namespace n on n.oid = t.relnamespace
where not tg.tgisinternal and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
union all
select n.nspname, '', 'function',
       -- Procedures spell out the default IN: `noop(IN n integer)`.
       p.proname || '(' || regexp_replace(pg_get_function_arguments(p.oid), '(^|, )IN ', '\\1', 'g') || ')',
       case p.prokind when 'p' then 'procedure' else pg_get_function_result(p.oid) end,
       pg_get_functiondef(p.oid) || ';'
from pg_proc p
join pg_namespace n on n.oid = p.pronamespace
where p.prokind <> 'a' and n.nspname <> 'information_schema' and n.nspname not like 'pg\\_%'
  and not exists (select 1 from pg_depend d where d.classid = 'pg_proc'::regclass and d.objid = p.oid and d.deptype = 'e')
order by 1, 2, 3, 4";

const SQLITE_OBJECTS: &str = "
select 'main', m.name, 'index', il.name,
       case when il.\"unique\" then 'unique ' else '' end
         || '(' || (select group_concat(ii.name, ', ') from pragma_index_info(il.name) ii) || ')',
       coalesce((select s.sql || ';' from sqlite_master s where s.type = 'index' and s.name = il.name),
                '-- Made by SQLite for a primary key or unique constraint of ' || m.name || '.')
from sqlite_master m join pragma_index_list(m.name) il
where m.type = 'table' and m.name not like 'sqlite\\_%' escape '\\'
union all
select 'main', m.name, 'foreign key',
       '(' || group_concat(fk.\"from\", ', ') || ') → ' || fk.\"table\" || coalesce('(' || group_concat(fk.\"to\", ', ') || ')', ''),
       '',
       '-- In the definition of ' || m.name || ':' || char(10) || m.sql || ';'
from sqlite_master m join pragma_foreign_key_list(m.name) fk
where m.type = 'table'
group by m.name, fk.id
union all
select 'main', tbl_name, 'trigger', name, '', sql || ';' from sqlite_master where type = 'trigger'
order by 1, 2, 3, 4";

impl Session {
    /// Reads the database's tables, their columns and other objects. Awaitable from any executor.
    pub async fn schema(&self) -> Result<Vec<Schema>, String> {
        let (sql, objects) = match self {
            Session::Pg(_) => (PG, PG_OBJECTS),
            Session::Sqlite { .. } => (SQLITE, SQLITE_OBJECTS),
            Session::Synthetic { .. } => return Ok(vec![]),
        };
        let mut schemas = build(&collect(self.query(sql.to_string())).await?);
        // Tables are what matter most: show them even if this fails (permissions, an old server).
        match collect(self.query(objects.to_string())).await {
            Ok(rs) => attach(&mut schemas, &rs),
            Err(e) => eprintln!("couldn't load indexes, triggers and functions: {e}"),
        }
        Ok(schemas)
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
            schemas.push(Schema { name: schema.into(), tables: vec![], functions: vec![] });
        }
        let tables = &mut schemas.last_mut().unwrap().tables;
        if tables.last().is_none_or(|t| t.name != table) {
            let kind = match text(2) {
                "view" => TableKind::View,
                "matview" => TableKind::MaterializedView,
                "foreign" => TableKind::ForeignTable,
                _ => TableKind::Table,
            };
            tables.push(Table { name: table.into(), kind, columns: vec![], indexes: vec![], foreign_keys: vec![], triggers: vec![] });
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

/// Puts each object row of [`PG_OBJECTS`]/[`SQLITE_OBJECTS`] on its table or schema.
// ponytail: a linear search for each row's table; a map if schemas with
// thousands of tables make loading slow.
fn attach(schemas: &mut Vec<Schema>, rs: &ResultSet) {
    for r in 0..rs.rows() {
        let text = |c| rs.get(r, c).unwrap_or_default();
        let (schema, table, kind) = (text(0), text(1), text(2));
        let mut object = Object { name: text(3).into(), detail: text(4).into(), definition: text(5).into() };
        if kind == "function" {
            // A schema with only functions isn't listed yet.
            if !schemas.iter().any(|s| s.name == schema) {
                schemas.push(Schema { name: schema.into(), tables: vec![], functions: vec![] });
            }
            schemas.iter_mut().find(|s| s.name == schema).unwrap().functions.push(object);
            continue;
        }
        // Not found: on a table that isn't listed, such as a partition.
        let Some(t) = schemas.iter_mut().find(|s| s.name == schema).and_then(|s| s.tables.iter_mut().find(|t| t.name == table)) else {
            continue;
        };
        match kind {
            "index" => t.indexes.push(object),
            "foreign key" => t.foreign_keys.push(object),
            _ => {
                object.detail = trigger_timing(&object.definition);
                t.triggers.push(object);
            }
        }
    }
}

/// "before update" from `CREATE TRIGGER x BEFORE UPDATE ON t …`.
fn trigger_timing(definition: &str) -> String {
    let upper = definition.to_ascii_uppercase();
    [" BEFORE ", " AFTER ", " INSTEAD OF "]
        .iter()
        .find_map(|w| {
            let start = upper.find(w)? + 1;
            let end = start + upper[start..].find(" ON ")?;
            Some(definition[start..end].to_lowercase())
        })
        .unwrap_or_default()
}

/// `"name"` with inner quotes doubled; valid in both Postgres and SQLite.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `"schema"."table"`, or just `"table"` on SQLite, whose only schema here is "main".
pub fn qualified(session: &Session, schema: &str, table: &str) -> String {
    match session {
        Session::Sqlite { .. } => quote_ident(table),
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
    use crate::query::RT;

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
             create table \"we\"\"ird\" (x references users (id));
             create view active as select id from users;
             create unique index users_email on users (email);
             create trigger users_touch after update on users begin select 1; end;",
        )
        .unwrap();
        drop(conn);
        let session = Session::Sqlite { path: path.to_string_lossy().into(), read_only: false };
        let schemas = RT.block_on(session.schema()).unwrap();
        assert_eq!(schemas.len(), 1);
        let tables = &schemas[0].tables;
        let names: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        assert_eq!(names, [("active", TableKind::View), ("users", TableKind::Table), ("we\"ird", TableKind::Table)]);
        assert_eq!(
            tables[1].columns,
            [col("id", "INTEGER", true, true), col("email", "TEXT", false, false), col("bio", "TEXT", true, false)]
        );
        let names = |objects: &[Object]| objects.iter().map(|o| (o.name.clone(), o.detail.clone())).collect::<Vec<_>>();
        assert_eq!(names(&tables[1].indexes), [("users_email".into(), "unique (email)".into())]);
        assert_eq!(names(&tables[1].triggers), [("users_touch".into(), "after update".into())]);
        assert!(tables[1].triggers[0].definition.starts_with("CREATE TRIGGER users_touch"));
        assert_eq!(names(&tables[2].foreign_keys), [("(x) → users(id)".into(), String::new())]);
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
            create table yadbc_t.parted_2026 partition of yadbc_t.parted for values from ('2026-01-01') to ('2027-01-01');
            create table yadbc_t.lines (order_id bigint, line int, foreign key (order_id, line) references yadbc_t.orders);
            create index lines_order on yadbc_t.lines (order_id);
            create function yadbc_t.touch() returns trigger language plpgsql as $$ begin return new; end $$;
            create trigger lines_touch before insert or update on yadbc_t.lines for each row execute function yadbc_t.touch();
            create procedure yadbc_t.noop(n int) language sql as $$ select 1 $$;";
        RT.block_on(collect(session.query(setup.into()))).unwrap();
        let schemas = RT.block_on(session.schema()).unwrap();
        let s = schemas.iter().find(|s| s.name == "yadbc_t").expect("schema listed");
        let names: Vec<_> = s.tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        // The partition is left out; its parent stands for it.
        assert_eq!(
            names,
            [
                ("empty", TableKind::Table),
                ("lines", TableKind::Table),
                ("orders", TableKind::Table),
                ("parted", TableKind::Table),
                ("totals", TableKind::MaterializedView)
            ]
        );
        assert!(s.tables[0].columns.is_empty());
        assert_eq!(
            s.tables[2].columns,
            [
                col("id", "bigint", false, true),
                col("line", "integer", false, true),
                col("note", "character varying(20)", true, false)
            ]
        );
        assert!(!schemas.iter().any(|s| s.name == "pg_catalog" || s.name == "information_schema"));
        fn objs(objects: &[Object]) -> Vec<(&str, &str)> {
            objects.iter().map(|o| (o.name.as_str(), o.detail.as_str())).collect()
        }
        let lines = s.tables.iter().find(|t| t.name == "lines").unwrap();
        let orders = s.tables.iter().find(|t| t.name == "orders").unwrap();
        assert_eq!(objs(&lines.indexes), [("lines_order", "(order_id)")]);
        assert_eq!(objs(&orders.indexes), [("orders_pkey", "unique (id, line)")]);
        assert_eq!(objs(&lines.foreign_keys), [("lines_order_id_line_fkey", "(order_id, line) → yadbc_t.orders(id, line)")]);
        assert_eq!(objs(&lines.triggers), [("lines_touch", "before insert or update")]);
        assert_eq!(objs(&s.functions), [("noop(n integer)", "procedure"), ("touch()", "trigger")]);
        assert!(s.functions[1].definition.starts_with("CREATE OR REPLACE FUNCTION yadbc_t.touch()"));
        RT.block_on(collect(session.query("drop schema yadbc_t cascade".into()))).unwrap();
    }
}
