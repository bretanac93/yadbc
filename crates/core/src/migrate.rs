//! Comparing two schemas of the same engine, and the SQL that makes one, the
//! target, match the other, the source. Nothing runs here: the script is for a
//! person to read, edit and run.
//!
//! Each driver's `migrate` module splits its tables into [`Parts`] and spells
//! the steps; what differs and in which order it's changed is decided here.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::future::try_join_all;

use crate::Session;
use crate::dialect::Dialect;
use crate::drivers::{mysql, pg, sqlite};
use crate::schema::{TableKind, collect};
use crate::structure::{Column, Structure, structure};

/// Connections reading a schema at once: each table takes a few queries, one
/// after another, so a distant server would take minutes over a large schema.
const READERS: usize = 4;
/// Fewer tables than this for each reader aren't worth connecting for.
const TABLES_PER_READER: usize = 8;

/// A schema's tables and views, as read.
#[derive(Debug)]
pub struct Snapshot {
    schema: String,
    dialect: Dialect,
    objects: Vec<Object>,
}

#[derive(Debug)]
struct Object {
    name: String,
    kind: TableKind,
    structure: Result<Structure, String>,
}

/// How far reading a schema has got.
#[derive(Debug, Default)]
pub struct Progress {
    done: AtomicUsize,
    total: AtomicUsize,
}

impl Progress {
    /// Tables read, and how many there are; both 0 until that's known.
    pub fn get(&self) -> (usize, usize) {
        (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed))
    }
}

/// Reads every table and view of `schema`, on connections of its own.
///
/// # Errors
/// When the server can't be reached or its tables can't be listed. One table
/// that can't be read doesn't fail the rest: [`compare`] says so of it.
pub async fn read(session: &Session, schema: &str, progress: &Progress) -> Result<Snapshot, String> {
    let first = reader(session).await?;
    let found = first.tables(Some(schema)).await?;
    let tables: Vec<(String, TableKind)> = found.into_iter().flat_map(|s| s.tables).map(|t| (t.name, t.kind)).collect();
    progress.total.store(tables.len(), Ordering::Relaxed);
    let more = (tables.len() / TABLES_PER_READER).min(READERS - 1);
    let mut readers = vec![first];
    readers.extend(try_join_all((0..more).map(|_| reader(session))).await?);
    let next = AtomicUsize::new(0);
    let (tables, next) = (&tables, &next);
    let read = readers.iter().map(|session| async move {
        let mut out = vec![];
        while let Some((name, kind)) = tables.get(next.fetch_add(1, Ordering::Relaxed)) {
            let structure = structure(session, schema, name).await;
            progress.done.fetch_add(1, Ordering::Relaxed);
            out.push(Object { name: name.clone(), kind: *kind, structure });
        }
        out
    });
    let mut objects: Vec<Object> = futures_util::future::join_all(read).await.into_iter().flatten().collect();
    objects.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Snapshot { schema: schema.into(), dialect: session.dialect(), objects })
}

/// A connection to read a schema on.
async fn reader(session: &Session) -> Result<Session, String> {
    let session = session.fork().await?;
    if matches!(session, Session::Pg(_)) {
        // Postgres leaves out the schema of what's on the search path, and that
        // can be another one on each side.
        collect(session.query("set search_path = ''".into())).await?;
    }
    Ok(session)
}

/// A table in pieces, spelled as in the target.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Parts {
    pub(crate) columns: Vec<Piece>,
    /// Primary key, unique, check: all but foreign keys.
    pub(crate) constraints: Vec<Piece>,
    pub(crate) foreign_keys: Vec<Piece>,
    pub(crate) indexes: Vec<Piece>,
    /// What follows the columns, such as MySQL's engine and character set.
    pub(crate) options: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Piece {
    /// For a constraint without a name, its definition.
    pub(crate) name: String,
    /// The SQL after the name.
    pub(crate) definition: String,
    /// The same without what's only a way of writing it.
    pub(crate) same_as: String,
    /// For a column.
    pub(crate) column: Option<Column>,
}

impl Piece {
    pub(crate) fn new(name: impl Into<String>, definition: impl Into<String>) -> Self {
        let definition = definition.into();
        Self { name: name.into(), same_as: definition.clone(), definition, column: None }
    }

    /// # Panics
    /// When the piece isn't a column's.
    pub(crate) fn column(&self) -> &Column {
        self.column.as_ref().expect("a column's piece has its column")
    }
}

/// When a step runs, whatever table it's for: foreign keys go first and come
/// last, so neither the order of the tables nor a cycle of them matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    DropForeignKeys,
    DropRules,
    DropTables,
    /// What new columns and tables need first, such as a sequence.
    Prepare,
    CreateTables,
    Columns,
    AddRules,
    AddForeignKeys,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Step {
    pub(crate) phase: Phase,
    pub(crate) sql: String,
    /// The table, when `sql` is a clause of one `alter table`: MySQL can only
    /// make some changes together, such as a new key and its auto_increment.
    pub(crate) clause_of: Option<String>,
}

impl Step {
    pub(crate) fn new(phase: Phase, sql: impl Into<String>) -> Self {
        Self { phase, sql: sql.into(), clause_of: None }
    }
}

/// What a difference is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Table,
    Column,
    Constraint,
    ForeignKey,
    Index,
    Trigger,
    Options,
    View,
}

impl What {
    pub fn label(self) -> &'static str {
        match self {
            What::Table => "Table",
            What::Column => "Column",
            What::Constraint => "Constraint",
            What::ForeignKey => "Foreign key",
            What::Index => "Index",
            What::Trigger => "Trigger",
            What::Options => "Options",
            What::View => "View",
        }
    }
}

/// What applying a difference does to the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Only the source has it.
    Add,
    /// Only the target has it.
    Remove,
    Change,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Difference {
    pub table: String,
    pub what: What,
    /// Empty for the table itself, or one without a name.
    pub name: String,
    pub change: Change,
    /// How the target has it now, and how the source does.
    pub target: Option<String>,
    pub source: Option<String>,
    /// What's lost by applying it, if anything can be.
    pub risk: Option<&'static str>,
    /// How to apply it, or why there's no SQL for it.
    steps: Result<Vec<Step>, String>,
}

impl Difference {
    /// Why it has to be made by hand; `None` when the script can.
    pub fn unsupported(&self) -> Option<&str> {
        self.steps.as_ref().err().map(String::as_str)
    }
}

const DROPS_TABLE: &str = "Deletes the table and its rows.";
const DROPS_COLUMN: &str = "Deletes the column and its values.";
const CONVERTS: &str = "Converts the values. That can fail, or lose digits or text.";
pub(crate) const REPLACES_COLUMN: &str = "Replaces the column. Its values are lost.";

/// What differs between two schemas, table by table.
///
/// # Errors
/// When they're of different engines, whose types and SQL can't be compared.
pub fn compare(source: &Snapshot, target: &Snapshot) -> Result<Vec<Difference>, String> {
    if source.dialect != target.dialect {
        return Err("Source and target are different database engines. Choose two of the same kind.".into());
    }
    let dialect = target.dialect;
    let names: BTreeSet<&str> = source.objects.iter().chain(&target.objects).map(|o| o.name.as_str()).collect();
    let find = |side: &'_ Snapshot, name: &str| side.objects.iter().position(|o| o.name == name);
    let mut out = vec![];
    for name in names {
        let (s, t) = (find(source, name).map(|i| &source.objects[i]), find(target, name).map(|i| &target.objects[i]));
        let to = Place { dialect, from: &source.schema, schema: &target.schema, name };
        objects(s, t, &to, &mut out);
    }
    Ok(out)
}

/// Where a table is, and will be.
struct Place<'a> {
    dialect: Dialect,
    /// The source's schema.
    from: &'a str,
    /// The target's.
    schema: &'a str,
    name: &'a str,
}

impl Place<'_> {
    fn table(&self) -> String {
        self.dialect.table(self.schema, self.name)
    }

    /// The source's SQL as it would be in the target.
    fn moved(&self, sql: &str) -> String {
        requalify(sql, self.from, &self.dialect.ident(self.schema), self.dialect.quote)
    }

    /// The target's own SQL, its schema spelled the same way.
    fn own(&self, sql: &str) -> String {
        requalify(sql, self.schema, &self.dialect.ident(self.schema), self.dialect.quote)
    }

    fn difference(&self, what: What, name: &str, change: Change) -> Difference {
        Difference { table: self.name.into(), what, name: name.into(), change, target: None, source: None, risk: None, steps: Ok(vec![]) }
    }
}

/// Compares one table or view, present on at least one side.
fn objects(source: Option<&Object>, target: Option<&Object>, to: &Place, out: &mut Vec<Difference>) {
    let change = match (source, target) {
        (Some(_), None) => Change::Add,
        (None, _) => Change::Remove,
        (Some(_), Some(_)) => Change::Change,
    };
    for (object, side) in [(source, "source"), (target, "target")] {
        if let Some(Err(e)) = object.map(|o| &o.structure) {
            let what = if object.is_some_and(|o| o.kind == TableKind::Table) { What::Table } else { What::View };
            out.push(Difference { steps: Err(format!("Couldn't be read in the {side}: {e}")), ..to.difference(what, "", change) });
            return;
        }
    }
    let s = source.and_then(|o| o.structure.as_ref().ok());
    let t = target.and_then(|o| o.structure.as_ref().ok());
    // Views, and tables whose definition says more than their parts.
    if let Some(odd) = [s, t].into_iter().flatten().find(|s| s.kind != "table") {
        let (before, after) = (t.map(|t| to.own(&t.create)), s.map(|s| to.moved(&s.create)));
        if before != after || s.map(|s| &s.kind) != t.map(|t| &t.kind) {
            let what = if odd.kind == "partitioned table" { What::Table } else { What::View };
            let why = format!("A {} isn't migrated. Change it by hand.", odd.kind);
            out.push(Difference { target: before, source: after, steps: Err(why), ..to.difference(what, "", change) });
        }
        return;
    }
    let table = to.table();
    let parts = |s: &Structure, spell: &dyn Fn(&str) -> String| match to.dialect {
        Dialect::MYSQL => mysql::migrate::parts(s),
        Dialect::SQLITE => sqlite::migrate::parts(s),
        _ => pg::migrate::parts(s, spell),
    };
    let (s_parts, t_parts) = (s.map(|s| parts(s, &|sql| to.moved(sql))), t.map(|t| parts(t, &|sql| to.own(sql))));
    match (&s_parts, &t_parts) {
        (Some(new), None) => {
            let steps = match to.dialect {
                Dialect::MYSQL => mysql::migrate::create(&table, new),
                Dialect::SQLITE => sqlite::migrate::create(s.expect("its parts came from it"), new),
                _ => pg::migrate::create(&table, new),
            };
            let shown = s.map(|s| to.moved(&s.create));
            out.push(Difference { source: shown, steps: Ok(steps), ..to.difference(What::Table, "", change) });
        }
        (None, Some(_)) => {
            let steps = vec![Step::new(Phase::DropTables, format!("drop table {table}"))];
            // Its own keys go with it, but others can be on both.
            let foreign = t_parts.iter().flat_map(|p| &p.foreign_keys).filter_map(|k| drop_piece(to.dialect, &table, What::ForeignKey, k).ok()).flatten();
            let steps = foreign.chain(steps).collect();
            out.push(Difference { target: t.map(|t| to.own(&t.create)), risk: Some(DROPS_TABLE), steps: Ok(steps), ..to.difference(What::Table, "", change) });
        }
        (Some(new), Some(old)) => {
            for (what, new, old) in [
                (What::Column, &new.columns, &old.columns),
                (What::Constraint, &new.constraints, &old.constraints),
                (What::ForeignKey, &new.foreign_keys, &old.foreign_keys),
                (What::Index, &new.indexes, &old.indexes),
            ] {
                pieces(what, new, old, to, &table, out);
            }
            if new.options != old.options {
                let steps = Err("Table options aren't migrated. Change them by hand.".into());
                out.push(Difference { target: Some(old.options.clone()), source: Some(new.options.clone()), steps, ..to.difference(What::Options, "", Change::Change) });
            }
        }
        (None, None) => {}
    }
    // Dropping a table takes its triggers along, so there's nothing to say.
    if let Some(s) = s {
        triggers(s, t, to, out);
    }
}

/// Triggers run functions and statements that may not exist in the target, so
/// they're only pointed out.
fn triggers(source: &Structure, target: Option<&Structure>, to: &Place, out: &mut Vec<Difference>) {
    let new: Vec<(&str, String)> = source.triggers.iter().map(|t| (t.name.as_str(), to.moved(&t.definition))).collect();
    let old: Vec<(&str, String)> = target.iter().flat_map(|t| &t.triggers).map(|t| (t.name.as_str(), to.own(&t.definition))).collect();
    let names: BTreeSet<&str> = new.iter().chain(&old).map(|(name, _)| *name).collect();
    for name in names {
        let of = |all: &[(&str, String)]| all.iter().find(|(n, _)| *n == name).map(|(_, sql)| sql.clone());
        let (source, target) = (of(&new), of(&old));
        if source != target {
            let change = change(source.is_some(), target.is_some());
            let steps = Err("Triggers aren't migrated. Change it by hand.".into());
            out.push(Difference { target, source, steps, ..to.difference(What::Trigger, name, change) });
        }
    }
}

fn change(source: bool, target: bool) -> Change {
    match (source, target) {
        (true, false) => Change::Add,
        (false, _) => Change::Remove,
        (true, true) => Change::Change,
    }
}

/// Compares the pieces of a table that both sides have: in the source's order,
/// then those only the target has.
fn pieces(what: What, source: &[Piece], target: &[Piece], to: &Place, table: &str, out: &mut Vec<Difference>) {
    let named = |all: &'_ [Piece], name: &str| all.iter().position(|p| p.name == name);
    let shown = |p: &Piece| if p.name == p.definition { String::new() } else { p.name.clone() };
    for new in source {
        let old = named(target, &new.name).map(|i| &target[i]);
        if old.is_some_and(|old| old.same_as == new.same_as) {
            continue;
        }
        let steps = match old {
            Some(old) => change_piece(to.dialect, table, what, old, new),
            None => add_piece(to.dialect, table, what, new),
        };
        let converts = |old: &Piece| match (&old.column, &new.column) {
            (Some(old), Some(new)) if replaces(old, new) => Some(REPLACES_COLUMN),
            (Some(old), Some(new)) if !old.data_type.eq_ignore_ascii_case(&new.data_type) => Some(CONVERTS),
            _ => None,
        };
        out.push(Difference {
            target: old.map(|p| p.definition.clone()),
            source: Some(new.definition.clone()),
            risk: old.and_then(converts),
            steps,
            ..to.difference(what, &shown(new), change(true, old.is_some()))
        });
    }
    for old in target.iter().filter(|p| named(source, &p.name).is_none()) {
        out.push(Difference {
            target: Some(old.definition.clone()),
            risk: (what == What::Column).then_some(DROPS_COLUMN),
            steps: drop_piece(to.dialect, table, what, old),
            ..to.difference(what, &shown(old), Change::Remove)
        });
    }
}

/// Whether a column's values are computed from others.
pub(crate) fn is_computed(column: &Column) -> bool {
    column.default.as_deref().is_some_and(|d| d.starts_with("generated always as ("))
}

/// Whether a column that holds values becomes one that computes them.
fn replaces(old: &Column, new: &Column) -> bool {
    is_computed(new) && !is_computed(old)
}

fn add_piece(dialect: Dialect, table: &str, what: What, new: &Piece) -> Result<Vec<Step>, String> {
    match dialect {
        Dialect::MYSQL => Ok(mysql::migrate::add(table, what, new)),
        Dialect::SQLITE => sqlite::migrate::add(table, what, new),
        _ => Ok(pg::migrate::add(table, what, new)),
    }
}

fn drop_piece(dialect: Dialect, table: &str, what: What, old: &Piece) -> Result<Vec<Step>, String> {
    match dialect {
        Dialect::MYSQL => Ok(mysql::migrate::drop(table, what, old)),
        Dialect::SQLITE => sqlite::migrate::drop(table, what, old),
        _ => Ok(pg::migrate::drop(table, what, old)),
    }
}

fn change_piece(dialect: Dialect, table: &str, what: What, old: &Piece, new: &Piece) -> Result<Vec<Step>, String> {
    if what != What::Column {
        let mut steps = drop_piece(dialect, table, what, old)?;
        steps.extend(add_piece(dialect, table, what, new)?);
        return Ok(steps);
    }
    match dialect {
        Dialect::MYSQL => Ok(mysql::migrate::change_column(table, new)),
        Dialect::SQLITE => Err("SQLite can't change a column in place. Recreate the table by hand.".into()),
        _ => Ok(pg::migrate::change_column(table, old.column(), new)),
    }
}

/// `sql` with names in the schema `from` moved to `to`, already quoted. The
/// database writes a schema bare or quoted as it sees fit: both are found.
fn requalify(sql: &str, from: &str, to: &str, quote: char) -> String {
    let quoted = format!("{quote}{}{quote}.", from.replace(quote, &format!("{quote}{quote}")));
    let bare = format!("{from}.");
    let mut out = String::with_capacity(sql.len());
    let mut rest = sql;
    let mut before = None;
    while let Some(c) = rest.chars().next() {
        // Not in the middle of a name, nor after `other.`.
        let starts = before.is_none_or(|b: char| !b.is_alphanumeric() && !['_', '$', '.', quote].contains(&b));
        if let Some(after) = rest.strip_prefix(&quoted).or_else(|| rest.strip_prefix(&bare)).filter(|_| starts) {
            out.push_str(to);
            out.push('.');
            (rest, before) = (after, Some('.'));
        } else {
            out.push(c);
            (rest, before) = (&rest[c.len_utf8()..], Some(c));
        }
    }
    out
}

/// The script that applies `chosen`, in an order that works whatever they are.
/// `source` and `target` name the two sides, and `dialect` is the target's. Those
/// with no SQL are left out; empty if that's all of them.
pub fn script<'a>(chosen: impl IntoIterator<Item = &'a Difference>, source: &str, target: &str, dialect: Dialect) -> String {
    let mut steps: Vec<(&Step, Option<&str>)> =
        chosen.into_iter().filter_map(|d| Some((d.steps.as_ref().ok()?, d.risk))).flat_map(|(steps, risk)| steps.iter().map(move |s| (s, risk))).collect();
    if steps.is_empty() {
        return String::new();
    }
    // Stable, so each table's steps keep their order.
    steps.sort_by_key(|(s, _)| s.phase);
    // Names go in comments: a line break would end one.
    let line = |s: &str| s.replace(['\n', '\r'], " ");
    let mut out = format!("-- Makes {} match {}.\n", line(target), line(source));
    let risky = steps.iter().any(|(_, risk)| risk.is_some());
    if risky {
        out += "-- Steps marked DESTRUCTIVE can lose data. Back up first.\n";
    }
    // MySQL commits before and after each of these statements.
    let whole = dialect != Dialect::MYSQL;
    out += if whole { "\nbegin;\n" } else { "-- MySQL can't undo these: if one fails, those before it stay.\n" };
    let mut done = vec![false; steps.len()];
    for i in 0..steps.len() {
        if std::mem::replace(&mut done[i], true) {
            continue;
        }
        let (step, risk) = steps[i];
        let mut risks: Vec<&str> = risk.into_iter().collect();
        let sql = match &step.clause_of {
            None => step.sql.clone(),
            Some(table) => {
                let mut clauses = vec![step.sql.as_str()];
                for j in i + 1..steps.len() {
                    if !done[j] && steps[j].0.clause_of.as_ref() == Some(table) {
                        done[j] = true;
                        clauses.push(&steps[j].0.sql);
                        risks.extend(steps[j].1.filter(|r| !risks.contains(r)));
                    }
                }
                format!("alter table {table}\n    {}", clauses.join(",\n    "))
            }
        };
        out.push('\n');
        // Dropping a table's keys first loses nothing by itself.
        if step.phase != Phase::DropForeignKeys && !matches!(step.phase, Phase::Prepare) {
            risks.iter().for_each(|r| out += &format!("-- DESTRUCTIVE: {r}\n"));
        }
        out += &format!("{sql};\n");
    }
    if whole {
        out += "\ncommit;\n";
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::RT;

    fn run(session: &Session, sql: &str) {
        RT.block_on(collect(session.query(sql.into()))).unwrap_or_else(|e| panic!("{e}\n{sql}"));
    }

    fn snapshot(session: &Session, schema: &str) -> Snapshot {
        RT.block_on(read(session, schema, &Progress::default())).unwrap()
    }

    fn rows(session: &Session, sql: &str) -> Vec<Vec<Option<String>>> {
        RT.block_on(crate::structure::rows(session, sql.into())).unwrap()
    }

    /// Applies every difference to the target and compares again. What's left
    /// must be only what had no SQL. Returns what differed.
    fn migrates(source: (&Session, &str), target: (&Session, &str)) -> Vec<Difference> {
        let before = compare(&snapshot(source.0, source.1), &snapshot(target.0, target.1)).unwrap();
        let sql = script(&before, "source", "target", target.0.dialect());
        run(target.0, &sql);
        let after = compare(&snapshot(source.0, source.1), &snapshot(target.0, target.1)).unwrap();
        let left: Vec<_> = after.iter().filter(|d| d.unsupported().is_none()).collect();
        assert!(left.is_empty(), "left: {left:#?}\nafter:\n{sql}");
        assert_eq!(script(&after, "source", "target", target.0.dialect()), "", "a migrated schema needs nothing more");
        before
    }

    fn summary(differences: &[Difference]) -> Vec<(String, What, String, Change, bool)> {
        differences.iter().map(|d| (d.table.clone(), d.what, d.name.clone(), d.change, d.risk.is_some())).collect()
    }

    fn all(expected: &[(&str, What, &str, Change, bool)]) -> Vec<(String, What, String, Change, bool)> {
        expected.iter().map(|(t, w, n, c, r)| (t.to_string(), *w, n.to_string(), *c, *r)).collect()
    }

    /// YADBC_TEST_PG
    #[test]
    fn pg_target_ends_up_like_the_source() {
        let Ok(url) = std::env::var("YADBC_TEST_PG") else { return };
        let session = Session::Pg(RT.block_on(crate::Pg::connect_url(&url)).unwrap());
        run(&session, "drop schema if exists yadbc_src cascade; drop schema if exists \"yadbc Dst\" cascade; create schema yadbc_src; create schema \"yadbc Dst\"");
        run(&session, "
            create table yadbc_src.teams (id serial primary key, lead int);
            create table yadbc_src.users (
                id bigint generated always as identity primary key,
                team_id int references yadbc_src.teams(id) on delete cascade,
                email text not null unique,
                age bigint default 18,
                total numeric(10,2) not null default 0 check (total >= 0),
                doubled numeric generated always as (total * 2) stored,
                counter serial);
            alter table yadbc_src.teams add foreign key (lead) references yadbc_src.users(id);
            create index users_age on yadbc_src.users (age) where age > 1;
            create view yadbc_src.adults as select id from yadbc_src.users;
            create function yadbc_src.touch() returns trigger language plpgsql as $$ begin return new; end $$;
            create trigger touched before update on yadbc_src.users for each row execute function yadbc_src.touch();");
        run(&session, "
            create table \"yadbc Dst\".users (
                id bigint primary key,
                email text,
                age text default '7',
                total numeric(10,2) not null default 5,
                doubled numeric,
                nick text);
            create index users_age on \"yadbc Dst\".users (age);
            create index users_nick on \"yadbc Dst\".users (nick);
            create table \"yadbc Dst\".old (id int primary key, parent int references \"yadbc Dst\".old(id));
            insert into \"yadbc Dst\".users (id, email, age, nick) values (1, 'a@b.c', '42', 'x');");
        let differences = migrates((&session, "yadbc_src"), (&session, "yadbc Dst"));
        use Change::{Add, Change as Alter, Remove};
        assert_eq!(
            summary(&differences),
            all(&[
                ("adults", What::View, "", Add, false),
                ("old", What::Table, "", Remove, true),
                ("teams", What::Table, "", Add, false),
                ("users", What::Column, "id", Alter, false),
                ("users", What::Column, "team_id", Add, false),
                ("users", What::Column, "email", Alter, false),
                ("users", What::Column, "age", Alter, true),
                ("users", What::Column, "total", Alter, false),
                ("users", What::Column, "doubled", Alter, true),
                ("users", What::Column, "counter", Add, false),
                ("users", What::Column, "nick", Remove, true),
                ("users", What::Constraint, "users_email_key", Add, false),
                ("users", What::Constraint, "users_total_check", Add, false),
                ("users", What::ForeignKey, "users_team_id_fkey", Add, false),
                ("users", What::Index, "users_age", Alter, false),
                ("users", What::Index, "users_nick", Remove, false),
                ("users", What::Trigger, "touched", Add, false),
            ])
        );
        let row = rows(&session, "select id, email, age, total from \"yadbc Dst\".users");
        assert_eq!(row, [["1", "a@b.c", "42", "5.00"].map(|v| Some(v.to_string()))], "the rows stay");
        // And back: the target's own shape, from the one it was given.
        run(&session, "alter table yadbc_src.users alter id drop identity, alter doubled drop expression, alter age type int, alter age drop default, alter email drop not null");
        migrates((&session, "yadbc_src"), (&session, "yadbc Dst"));
        run(&session, "drop schema yadbc_src cascade; drop schema \"yadbc Dst\" cascade");
    }

    /// YADBC_TEST_MYSQL
    #[test]
    fn mysql_target_ends_up_like_the_source() {
        let Some(my) = crate::tests::mysql() else { return };
        let session = Session::Mysql(my);
        run(&session, "drop database if exists yadbc_src; drop database if exists yadbc_dst; create database yadbc_src; create database yadbc_dst");
        run(&session, "
            create table yadbc_src.teams (id int auto_increment primary key, name varchar(20) comment 'a, (b)', lead_id bigint) auto_increment = 50;
            create table yadbc_src.users (
                id bigint auto_increment primary key,
                team_id int,
                email varchar(200) not null unique,
                age int default 18,
                total decimal(10,2) not null default 0,
                doubled decimal(12,2) generated always as (total * 2) stored,
                constraint positive check (total >= 0),
                constraint in_team foreign key (team_id) references yadbc_src.teams(id) on delete cascade);
            alter table yadbc_src.teams add constraint led_by foreign key (lead_id) references yadbc_src.users(id);
            create index users_age on yadbc_src.users (age, email(10));");
        run(&session, "
            create table yadbc_dst.old (id int primary key);
            create table yadbc_dst.users (
                id bigint not null,
                email varchar(200),
                age varchar(10) default '7',
                total decimal(10,2) not null default 5,
                nick text,
                old_id int,
                key users_age (age),
                constraint was foreign key (old_id) references yadbc_dst.old(id));
            insert into yadbc_dst.users (id, email, age) values (1, 'a@b.c', '42');");
        let differences = migrates((&session, "yadbc_src"), (&session, "yadbc_dst"));
        let risky: Vec<_> = differences.iter().filter(|d| d.risk.is_some()).map(|d| (d.table.as_str(), d.name.as_str())).collect();
        assert_eq!(risky, [("old", ""), ("users", "age"), ("users", "nick"), ("users", "old_id")]);
        assert!(differences.iter().all(|d| d.unsupported().is_none()));
        assert_eq!(rows(&session, "select id, email, age from yadbc_dst.users"), [["1", "a@b.c", "42"].map(|v| Some(v.to_string()))]);
        run(&session, "alter table yadbc_src.teams comment 'x'");
        let left = compare(&snapshot(&session, "yadbc_src"), &snapshot(&session, "yadbc_dst")).unwrap();
        assert_eq!(left.iter().map(|d| (d.what, d.unsupported().is_some())).collect::<Vec<_>>(), [(What::Options, true)]);
        run(&session, "drop database yadbc_src; drop database yadbc_dst");
    }

    #[test]
    fn sqlite_target_gets_what_it_can_and_the_rest_is_said() {
        let dir = std::env::temp_dir().join(format!("yadbc-migrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let open = |name: &str, sql: &str| {
            let path = dir.join(name);
            let _ = std::fs::remove_file(&path);
            rusqlite::Connection::open(&path).unwrap().execute_batch(sql).unwrap();
            Session::Sqlite(crate::Sqlite::new(path.to_string_lossy()))
        };
        let source = open("source.db", "
            create table teams (id integer primary key, name text);
            create table users (id integer primary key, email text not null, -- an address
                age int default 18, team int references teams(id), code text unique);
            create index users_age on users (age);
            create unique index teams_name on teams (name);
            create trigger touched after insert on teams begin select 1; end;");
        let target = open("target.db", "
            CREATE TABLE \"users\" ( \"id\" INTEGER PRIMARY KEY, email TEXT NOT NULL, age text, nick text);
            create index users_age on users (age desc);
            create table old (id int);
            insert into users values (1, 'a@b.c', '42', 'x');");
        let differences = migrates((&source, "main"), (&target, "main"));
        use Change::{Add, Change as Alter, Remove};
        assert_eq!(
            summary(&differences),
            all(&[
                ("old", What::Table, "", Remove, true),
                ("teams", What::Table, "", Add, false),
                ("teams", What::Trigger, "touched", Add, false),
                ("users", What::Column, "age", Alter, true),
                ("users", What::Column, "team", Add, false),
                ("users", What::Column, "code", Add, false),
                ("users", What::Column, "nick", Remove, true),
                ("users", What::Index, "users_age", Alter, false),
            ])
        );
        let by_hand: Vec<&str> = differences.iter().filter(|d| d.unsupported().is_some()).map(|d| d.name.as_str()).collect();
        assert_eq!(by_hand, ["touched", "age", "code"]);
        assert_eq!(rows(&target, "select id, email, age, team from users"), [[Some("1".into()), Some("a@b.c".into()), Some("42".into()), None]]);
        drop((source, target));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn table(name: &str, structure: Result<Structure, String>) -> Object {
        Object { name: name.into(), kind: TableKind::Table, structure }
    }

    fn pg(schema: &str, objects: Vec<Object>) -> Snapshot {
        Snapshot { schema: schema.into(), dialect: Dialect::POSTGRES, objects }
    }

    fn users(columns: &[(&str, &str)]) -> Structure {
        let columns = columns.iter().map(|(name, t)| Column { name: name.to_string(), data_type: t.to_string(), nullable: true, ..Column::default() }).collect();
        Structure { kind: "table".into(), columns, ..Structure::default() }
    }

    #[test]
    fn a_table_that_couldnt_be_read_is_never_changed() {
        let denied = || table("users", Err("permission denied".into()));
        let read = || table("users", Ok(users(&[("id", "integer")])));
        for (source, target) in [(vec![denied()], vec![read()]), (vec![read()], vec![denied()]), (vec![], vec![denied()])] {
            let found = compare(&pg("a", source), &pg("a", target)).unwrap();
            assert_eq!(found.len(), 1);
            assert!(found[0].unsupported().unwrap().contains("permission denied"));
            assert_eq!(script(&found, "a", "b", Dialect::POSTGRES), "");
        }
        let mysql = Snapshot { dialect: Dialect::MYSQL, ..pg("a", vec![]) };
        assert!(compare(&mysql, &pg("a", vec![])).is_err());
    }

    #[test]
    fn a_script_has_only_what_was_chosen_and_marks_what_loses_data() {
        let source = pg("a", vec![table("users", Ok(users(&[("id", "integer"), ("email", "text")])))]);
        let target = pg("b", vec![table("users", Ok(users(&[("id", "text"), ("nick", "text")])))]);
        let found = compare(&source, &target).unwrap();
        assert_eq!(found.iter().map(|d| (d.name.as_str(), d.risk)).collect::<Vec<_>>(), [("id", Some(CONVERTS)), ("email", None), ("nick", Some(DROPS_COLUMN))]);
        let safe = script(found.iter().filter(|d| d.risk.is_none()), "a\ndrop table x", "b", Dialect::POSTGRES);
        assert_eq!(safe, "-- Makes b match a drop table x.\n\nbegin;\n\nalter table \"b\".\"users\" add column \"email\" text;\n\ncommit;\n");
        let risky = script(&found[2..], "a", "b", Dialect::POSTGRES);
        assert!(risky.contains(&format!("-- DESTRUCTIVE: {DROPS_COLUMN}\nalter table \"b\".\"users\" drop column \"nick\";")), "{risky}");
    }

    #[test]
    fn schemas_are_renamed_only_where_theyre_named() {
        let to = |sql: &str, from: &str| requalify(sql, from, "\"new\"", '"');
        assert_eq!(to("REFERENCES app.users(id)", "app"), "REFERENCES \"new\".users(id)");
        assert_eq!(to("nextval('\"My app\".seq'::regclass)", "My app"), "nextval('\"new\".seq'::regclass)");
        assert_eq!(to("myapp.f(x.app.y) + app_.z", "app"), "myapp.f(x.app.y) + app_.z");
        assert_eq!(to("app.a, app.b é", "app"), "\"new\".a, \"new\".b é");
    }
}
