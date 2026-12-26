//! What's in a database: schemas, tables and views, and their columns, indexes,
//! foreign keys and triggers; and functions.

use crate::Session;
use crate::drivers::{mysql, pg, sqlite};
use crate::timeout::Late;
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
    /// The same foreign keys as [`Table::foreign_keys`], column by column, to follow.
    pub references: Vec<ForeignKey>,
}

/// A foreign key: `columns[i]` holds a value of `ref_columns[i]` in `ref_schema.ref_table`.
#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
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

// Each driver's query for columns gives (schema, table, kind, column, type,
// nullable, primary key): one row per column (or per table with no columns),
// sorted by schema (those on the session's search path first, in its order),
// then table, then column position. Every value is text: `kind` is one of
// table/view/matview/foreign, booleans are 1/0.
//
// Its `schema::OBJECTS` query gives (schema, table or "" for a function, kind,
// name, detail, definition), kind being index, foreign key, trigger or function.
//
// Its `schema::FOREIGN_KEYS` query gives (schema, table, constraint name, column,
// referenced schema, table and column): one row per column, a constraint's rows
// together and in order. A NULL referenced column means there's none to follow.
impl Session {
    /// Like [`Session::tables`], on a new connection if this one turns out to be
    /// closed. Returns the session to use from then on.
    pub async fn tables_again(self) -> (Session, Result<Vec<Schema>, String>) {
        let result = self.tables(None).await;
        if result.is_ok() || !self.is_closed() {
            return (self, result);
        }
        match self.fork().await {
            Ok(new) => {
                let result = new.tables(None).await;
                (new, result)
            }
            Err(e) => (self, Err(e)),
        }
    }

    /// Reads the database's tables and their columns, and nothing else yet:
    /// [`Session::objects`] has the rest, which can take as long again. Only those
    /// of the schema named `only`, if given.
    pub async fn tables(&self, only: Option<&str>) -> Result<Vec<Schema>, String> {
        // Asking for less only saves time, so an odd name isn't put in the query:
        // what a quote or backslash means there depends on the server's settings.
        let plain = only.filter(|s| s.is_ascii() && !s.contains(['\'', '\\', '\0']));
        let sql = match self {
            Session::Pg(_) => pg::schema::columns(plain),
            Session::Mysql(_) => mysql::schema::columns(plain),
            Session::Sqlite(_) => sqlite::schema::COLUMNS.to_string(),
            Session::Synthetic { .. } => return Ok(vec![]),
        };
        let mut schemas = build(&collect(self.query(sql)).await?);
        // The database may compare names more loosely, such as without case.
        schemas.retain(|s| only.is_none_or(|only| only == s.name));
        Ok(schemas)
    }

    /// Reads what [`Session::tables`] leaves out: indexes, foreign keys, triggers and functions.
    pub async fn objects(&self) -> Objects {
        let (objects, foreign_keys) = match self {
            Session::Pg(_) => (pg::schema::OBJECTS, pg::schema::FOREIGN_KEYS),
            Session::Mysql(_) => (mysql::schema::OBJECTS, mysql::schema::FOREIGN_KEYS),
            Session::Sqlite(_) => (sqlite::schema::OBJECTS, sqlite::schema::FOREIGN_KEYS),
            Session::Synthetic { .. } => return Objects { objects: Ok(ResultSet::default()), foreign_keys: Ok(ResultSet::default()) },
        };
        Objects {
            objects: collect(self.query(objects.to_string())).await,
            foreign_keys: collect(self.query(foreign_keys.to_string())).await,
        }
    }
}

/// A database's indexes, foreign keys, triggers and functions, as read.
pub struct Objects {
    objects: Result<ResultSet, String>,
    foreign_keys: Result<ResultSet, String>,
}

impl Objects {
    /// Puts each on its table or schema. Returns the error if some couldn't be read.
    pub fn attach(self, schemas: &mut Vec<Schema>) -> Option<String> {
        let objects = self.objects.map(|rs| attach(schemas, &rs));
        let foreign_keys = self.foreign_keys.map(|rs| attach_references(schemas, &rs));
        objects.and(foreign_keys).err()
    }
}

/// Runs a query to the end and keeps every row.
pub async fn collect(query: Query) -> Result<ResultSet, String> {
    let mut rs = ResultSet::default();
    while let Ok(ev) = query.events.recv().await {
        match ev {
            Event::Columns(empty) => rs = empty,
            Event::Rows(chunk) => rs.append(chunk),
            Event::Done { .. } => return Ok(rs),
            Event::Error { message, .. } => return Err(message),
            Event::TimedOut { after } => return Err(Late::Stopped(after).to_string()),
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
            tables.push(Table { name: table.into(), kind, columns: vec![], indexes: vec![], foreign_keys: vec![], triggers: vec![], references: vec![] });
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

/// Puts each row of a driver's `schema::OBJECTS` on its table or schema.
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
        let Some(t) = find_mut(schemas, schema, table) else {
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

/// Puts each foreign key of a driver's `schema::FOREIGN_KEYS` on its table.
fn attach_references(schemas: &mut [Schema], rs: &ResultSet) {
    let mut keys: Vec<(String, String, ForeignKey)> = vec![];
    for r in 0..rs.rows() {
        let text = |c| rs.get(r, c).unwrap_or_default().to_string();
        let (schema, table, name) = (text(0), text(1), text(2));
        let same = keys.last().is_some_and(|(s, t, fk)| (s, t, &fk.name) == (&schema, &table, &name));
        if !same {
            let fk = ForeignKey { name, columns: vec![], ref_schema: text(4), ref_table: text(5), ref_columns: vec![] };
            keys.push((schema, table, fk));
        }
        let fk = &mut keys.last_mut().unwrap().2;
        fk.columns.push(text(3));
        fk.ref_columns.extend(rs.get(r, 6).map(String::from));
    }
    for (schema, table, fk) in keys {
        // Not one value per column: nothing to follow.
        if fk.ref_columns.len() != fk.columns.len() {
            continue;
        }
        if let Some(t) = find_mut(schemas, &schema, &table) {
            t.references.push(fk);
        }
    }
}

/// The table `schema.table` among `schemas`, if listed.
pub fn find<'a>(schemas: &'a [Schema], schema: &str, table: &str) -> Option<&'a Table> {
    schemas.iter().find(|s| s.name == schema)?.tables.iter().find(|t| t.name == table)
}

fn find_mut<'a>(schemas: &'a mut [Schema], schema: &str, table: &str) -> Option<&'a mut Table> {
    schemas.iter_mut().find(|s| s.name == schema)?.tables.iter_mut().find(|t| t.name == table)
}

/// The foreign keys that reference `schema.table`, with the schema and table that hold each.
pub fn referencing<'a>(schemas: &'a [Schema], schema: &'a str, table: &'a str) -> impl Iterator<Item = (&'a str, &'a Table, &'a ForeignKey)> {
    schemas.iter().flat_map(move |s| {
        s.tables.iter().flat_map(move |t| {
            t.references.iter().filter(move |fk| fk.ref_schema == schema && fk.ref_table == table).map(move |fk| (s.name.as_str(), t, fk))
        })
    })
}

/// "before update" from `CREATE TRIGGER x BEFORE UPDATE ON t …`.
fn trigger_timing(definition: &str) -> String {
    let words: Vec<String> = definition.split_whitespace().map(str::to_lowercase).take_while(|w| w != "on").collect();
    let from = |starts: &[&str]| words.iter().position(|w| starts.contains(&w.as_str())).map(|i| words[i..].join(" "));
    // SQLite's default is before.
    from(&["before", "after", "instead"]).or_else(|| from(&["insert", "update", "delete"]).map(|event| format!("before {event}"))).unwrap_or_default()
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

    /// The query that reads this page, in the session's language: shown in the
    /// editor, so it can be changed and run again by hand.
    pub fn query(&self, session: &Session) -> String {
        let dialect = session.dialect();
        let mut sql = format!("select * from {}", dialect.table(&self.schema, &self.table));
        let filter = self.filter.trim().trim_end_matches(';');
        if !filter.is_empty() {
            // On its own line so a trailing `--` comment in the filter can't eat the rest.
            sql += &format!("\nwhere {filter}\n");
        }
        let sep = if sql.ends_with('\n') { "" } else { " " };
        if let Some((col, desc)) = &self.order {
            sql += &format!("{sep}order by {}{}", dialect.ident(col), if *desc { " desc" } else { "" });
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

    /// The tables with everything else on them.
    fn full(session: &Session) -> Vec<Schema> {
        RT.block_on(async {
            let mut schemas = session.tables(None).await.unwrap();
            assert_eq!(session.objects().await.attach(&mut schemas), None);
            schemas
        })
    }

    fn col(name: &str, data_type: &str, nullable: bool, primary_key: bool) -> Column {
        Column { name: name.into(), data_type: data_type.into(), nullable, primary_key }
    }

    #[test]
    fn trigger_timings_are_read_however_theyre_laid_out() {
        assert_eq!(trigger_timing("create trigger t\nafter update of a, b\non users begin select 1; end"), "after update of a, b");
        assert_eq!(trigger_timing("CREATE TRIGGER t INSTEAD OF DELETE ON v BEGIN SELECT 1; END"), "instead of delete");
        assert_eq!(trigger_timing("create trigger t delete on users begin select 'after'; end"), "before delete");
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
             create table zlinks (buyer int references users, seller int references users (id));
             create table zpairs (a int, b int, primary key (b, a));
             create table zpairs_child (x int, y int, foreign key (x, y) references zpairs);
             create view active as select id from users;
             create unique index users_email on users (email);
             create trigger users_touch after update on users begin select 1; end;",
        )
        .unwrap();
        drop(conn);
        let session = Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()));
        let schemas = full(&session);
        assert_eq!(schemas.len(), 1);
        // What shows first has every column and key already.
        let mut first = RT.block_on(session.tables(None)).unwrap();
        let columns = |s: &[Schema]| s[0].tables.iter().map(|t| (t.name.clone(), t.columns.clone())).collect::<Vec<_>>();
        assert_eq!(columns(&first), columns(&schemas));
        assert!(first[0].tables.iter().all(|t| t.indexes.is_empty() && t.references.is_empty()));
        // One part failing doesn't lose the other.
        let mut objects = RT.block_on(session.objects());
        objects.objects = Err("denied".into());
        assert_eq!(objects.attach(&mut first), Some("denied".into()));
        assert_eq!(first[0].tables[3].references, schemas[0].tables[3].references);
        let tables = &schemas[0].tables;
        let names: Vec<_> = tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        assert_eq!(
            names,
            [("active", TableKind::View), ("users", TableKind::Table), ("we\"ird", TableKind::Table), ("zlinks", TableKind::Table), ("zpairs", TableKind::Table), ("zpairs_child", TableKind::Table)]
        );
        assert_eq!(
            tables[1].columns,
            [col("id", "INTEGER", true, true), col("email", "TEXT", false, false), col("bio", "TEXT", true, false)]
        );
        let names = |objects: &[Object]| objects.iter().map(|o| (o.name.clone(), o.detail.clone())).collect::<Vec<_>>();
        assert_eq!(names(&tables[1].indexes), [("users_email".into(), "unique (email)".into())]);
        assert_eq!(names(&tables[1].triggers), [("users_touch".into(), "after update".into())]);
        assert!(tables[1].triggers[0].definition.starts_with("CREATE TRIGGER users_touch"));
        assert_eq!(names(&tables[2].foreign_keys), [("(x) → users(id)".into(), String::new())]);
        // `references users` means its primary key.
        let fk = |name: &str, col: &str| ForeignKey {
            name: name.into(),
            columns: vec![col.into()],
            ref_schema: "main".into(),
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
        };
        assert_eq!(tables[3].references, [fk("0", "seller"), fk("1", "buyer")]);
        // In the key's order, not the table's.
        assert_eq!((&tables[5].references[0].columns[..], &tables[5].references[0].ref_columns[..]), (&["x".to_string(), "y".into()][..], &["b".to_string(), "a".into()][..]));
        let from: Vec<_> = referencing(&schemas, "main", "users").map(|(s, t, fk)| (s, t.name.as_str(), fk.columns[0].as_str())).collect();
        assert_eq!(from, [("main", "we\"ird", "x"), ("main", "zlinks", "seller"), ("main", "zlinks", "buyer")]);
        // The generated SELECT works on the oddly named table.
        let mut b = Browse::new("main", "we\"ird");
        RT.block_on(collect(session.query(b.query(&session)))).unwrap();
        b = Browse { filter: "id > 0 -- comment".into(), order: Some(("id".into(), true)), page: 2, ..Browse::new("main", "users") };
        assert_eq!(b.query(&session), "select * from \"main\".\"users\"\nwhere id > 0 -- comment\norder by \"id\" desc limit 1000 offset 2000");
        RT.block_on(collect(session.query(b.query(&session)))).unwrap();
    }

    /// One schema's tables are what the whole catalog has of it, whatever its name
    /// and the server's quoting, and a name never runs as SQL.
    /// `create` makes a schema of the name given, holding a table `t`.
    fn only_one_schema(session: &Session, create: impl Fn(&str) -> String, drop: impl Fn(&str) -> String) {
        const NAMES: [&str; 5] = ["yadbc only", "YADBC only", "yadbc'); drop table t; --", "yadbc\\' or 1=1 -- x", "yadbc é"];
        let run = |sql: String| RT.block_on(collect(session.query(sql))).unwrap();
        for name in NAMES {
            run(create(&session.dialect().ident(name)));
        }
        let all = RT.block_on(session.tables(None)).unwrap();
        for name in NAMES.into_iter().chain(["yadbc_nowhere", "yadbc%", "", "a\0b", "yadbc only "]) {
            let expected: Vec<_> = all.iter().filter(|s| s.name == name).cloned().collect();
            assert_eq!(expected.len(), usize::from(NAMES.contains(&name)), "{name:?}");
            assert_eq!(RT.block_on(session.tables(Some(name))).unwrap(), expected, "{name:?}");
        }
        for name in NAMES {
            run(drop(&session.dialect().ident(name)));
        }
    }

    /// YADBC_TEST_MYSQL: databases are listed as schemas, the connected one first.
    #[test]
    fn mysql_schema() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        let setup = "drop database if exists yadbc_m;
            create database yadbc_m;
            create table yadbc_m.orders (id bigint, line int, note varchar(20), primary key (id, line));
            create table yadbc_m.lines (order_id bigint, line int, foreign key (order_id, line) references yadbc_m.orders (id, line));
            create view yadbc_m.totals as select id, count(*) n from yadbc_m.orders group by id;
            create trigger yadbc_m.lines_touch before insert on yadbc_m.lines for each row set new.line = new.line;
            create function yadbc_m.twice(n int) returns int deterministic return n * 2;
            create procedure yadbc_m.noop(in n int, out m int) select 1;
            create table if not exists yadbc_test.yadbc_schema_here (x int);";
        RT.block_on(collect(session.query(setup.into()))).unwrap();
        let schemas = full(&session);
        assert_eq!(schemas[0].name, "yadbc_test", "the connected database comes first");
        assert!(!schemas.iter().any(|s| ["mysql", "sys", "information_schema", "performance_schema"].contains(&s.name.as_str())));
        let s = schemas.iter().find(|s| s.name == "yadbc_m").expect("database listed");
        let names: Vec<_> = s.tables.iter().map(|t| (t.name.as_str(), t.kind)).collect();
        assert_eq!(names, [("lines", TableKind::Table), ("orders", TableKind::Table), ("totals", TableKind::View)]);
        assert_eq!(
            s.tables[1].columns,
            [col("id", "bigint", false, true), col("line", "int", false, true), col("note", "varchar(20)", true, false)]
        );
        fn objs(objects: &[Object]) -> Vec<(&str, &str)> {
            objects.iter().map(|o| (o.name.as_str(), o.detail.as_str())).collect()
        }
        let (lines, orders) = (&s.tables[0], &s.tables[1]);
        assert_eq!(objs(&orders.indexes), [("PRIMARY", "unique (id, line)")]);
        assert_eq!(objs(&lines.foreign_keys), [("lines_ibfk_1", "(order_id, line) → orders(id, line)")]);
        assert_eq!(
            lines.references,
            [ForeignKey {
                name: "lines_ibfk_1".into(),
                columns: vec!["order_id".into(), "line".into()],
                ref_schema: "yadbc_m".into(),
                ref_table: "orders".into(),
                ref_columns: vec!["id".into(), "line".into()],
            }]
        );
        assert_eq!(objs(&lines.triggers), [("lines_touch", "before insert")]);
        assert_eq!(objs(&s.functions), [("noop(n int, out m int)", "procedure"), ("twice(n int)", "int")]);
        assert!(s.functions[1].definition.starts_with("create function `twice`(n int) returns int\nreturn n * 2"), "{}", s.functions[1].definition);
        // The definitions run.
        let fk = lines.foreign_keys[0].definition.clone();
        RT.block_on(collect(session.query(format!("alter table yadbc_m.lines drop foreign key lines_ibfk_1; {fk}")))).unwrap();
        RT.block_on(collect(session.query("drop database yadbc_m".into()))).unwrap();

        // Not a test of its own: the catalog queries fail on tables dropped meanwhile.
        for mode in ["default", "'NO_BACKSLASH_ESCAPES,ANSI_QUOTES'"] {
            RT.block_on(collect(session.query(format!("set sql_mode = {mode}")))).unwrap();
            let create = |s: &str| format!("drop database if exists {s}; create database {s}; create table {s}.t (id int primary key)");
            only_one_schema(&session, create, |s| format!("drop database {s}"));
        }
    }

    #[test]
    fn a_dropped_connection_is_replaced() {
        let check = |session: Session, id: &str, kill: &str| {
            let other = RT.block_on(session.fork()).unwrap();
            let pid = RT.block_on(collect(session.query(id.into()))).unwrap().get(0, 0).unwrap().to_string();
            RT.block_on(collect(other.query(kill.replace("{}", &pid)))).unwrap();
            let (session, schemas) = RT.block_on(session.tables_again());
            assert!(schemas.is_ok(), "{:?}", schemas.err());
            assert!(!session.is_closed());
        };
        if let Ok(url) = std::env::var("YADBC_TEST_PG") {
            check(Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap()), "select pg_backend_pid()", "select pg_terminate_backend({})");
        }
        if let Some(my) = crate::tests::mysql() {
            check(Session::Mysql(my), "select connection_id()", "kill {}");
        }
    }

    #[test]
    fn pg_schema() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let server = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        // A database of its own: reading the catalog fails if another test drops a table meanwhile.
        for sql in ["drop database if exists yadbc_catalog with (force)", "create database yadbc_catalog"] {
            RT.block_on(collect(server.query(sql.into()))).unwrap();
        }
        let session = RT.block_on(server.with_database("yadbc_catalog")).unwrap();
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
        let schemas = full(&session);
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
        assert_eq!(
            lines.references,
            [ForeignKey {
                name: "lines_order_id_line_fkey".into(),
                columns: vec!["order_id".into(), "line".into()],
                ref_schema: "yadbc_t".into(),
                ref_table: "orders".into(),
                ref_columns: vec!["id".into(), "line".into()],
            }]
        );
        let from: Vec<_> = referencing(&schemas, "yadbc_t", "orders").map(|(s, t, _)| (s, t.name.as_str())).collect();
        assert_eq!(from, [("yadbc_t", "lines")]);
        assert_eq!(objs(&lines.triggers), [("lines_touch", "before insert or update")]);
        assert_eq!(objs(&s.functions), [("noop(n integer)", "procedure"), ("touch()", "trigger")]);
        assert!(s.functions[1].definition.starts_with("CREATE OR REPLACE FUNCTION yadbc_t.touch()"));
        RT.block_on(collect(session.query("drop schema yadbc_t cascade".into()))).unwrap();

        for mode in ["on", "off"] {
            RT.block_on(collect(session.query(format!("set standard_conforming_strings = {mode}")))).unwrap();
            let create = |s: &str| format!("drop schema if exists {s} cascade; create schema {s}; create table {s}.t (id int primary key)");
            only_one_schema(&session, create, |s| format!("drop schema {s} cascade"));
        }
        RT.block_on(collect(server.query("drop database yadbc_catalog with (force)".into()))).unwrap();
    }
}
