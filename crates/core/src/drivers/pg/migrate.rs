//! Postgres's part of [`crate::migrate`].

use crate::Dialect;
use crate::migrate::{Parts, Phase, Piece, Step, What, is_computed};
use crate::structure::{Column, Structure};

/// `spell` puts names in the target's schema.
pub(crate) fn parts(s: &Structure, spell: &dyn Fn(&str) -> String) -> Parts {
    let columns = s.columns.iter().map(|c| {
        let column = Column { data_type: spell(&c.data_type), default: c.default.as_deref().map(spell), comment: None, ..c.clone() };
        Piece { column: Some(column.clone()), ..Piece::new(&c.name, definition(&column)) }
    });
    let constraints = |foreign: bool| s.constraints.iter().filter(move |c| (c.detail == "foreign key") == foreign).map(|c| Piece::new(&c.name, spell(&c.definition))).collect();
    Parts {
        columns: columns.collect(),
        constraints: constraints(false),
        foreign_keys: constraints(true),
        // Those a constraint made come with it.
        indexes: s.indexes.iter().filter(|i| !i.detail.ends_with("(constraint)")).map(|i| Piece::new(&i.name, spell(&i.definition))).collect(),
        options: String::new(),
    }
}

fn definition(c: &Column) -> String {
    let default = match c.default.as_deref() {
        Some(d) if d.starts_with("generated ") => format!(" {d}"),
        Some(d) => format!(" default {d}"),
        None => String::new(),
    };
    format!("{}{default}{}", c.data_type, if c.nullable { "" } else { " not null" })
}

fn ident(name: &str) -> String {
    Dialect::POSTGRES.ident(name)
}

pub(crate) fn create(table: &str, parts: &Parts) -> Vec<Step> {
    let columns = parts.columns.iter().map(|c| format!("    {} {}", ident(&c.name), c.definition));
    let constraints = parts.constraints.iter().map(|c| format!("    constraint {} {}", ident(&c.name), c.definition));
    let body: Vec<String> = columns.chain(constraints).collect();
    let mut steps: Vec<Step> = parts.columns.iter().flat_map(|c| sequence(table, c.column(), Phase::CreateTables)).collect();
    // Before it's given an owner, which is in the same phase.
    steps.insert(steps.iter().position(|s| s.phase != Phase::Prepare).unwrap_or(steps.len()), Step::new(Phase::CreateTables, format!("create table {table} (\n{}\n)", body.join(",\n"))));
    for (what, pieces) in [(What::Index, &parts.indexes), (What::ForeignKey, &parts.foreign_keys)] {
        steps.extend(pieces.iter().flat_map(|p| add(table, what, p)));
    }
    steps.sort_by_key(|s| s.phase);
    steps
}

/// What a `serial` column's sequence takes: making it before the column that
/// draws from it, and tying it to that column, in `phase`, so they go together.
fn sequence(table: &str, c: &Column, phase: Phase) -> Vec<Step> {
    let Some(name) = c.default.as_deref().and_then(|d| d.strip_prefix("nextval('")?.strip_suffix("'::regclass)")) else { return vec![] };
    let name = name.replace("''", "'");
    let size = if ["smallint", "integer", "bigint"].contains(&c.data_type.as_str()) { format!(" as {}", c.data_type) } else { String::new() };
    vec![
        Step::new(Phase::Prepare, format!("create sequence if not exists {name}{size}")),
        Step::new(phase, format!("alter sequence {name} owned by {table}.{}", ident(&c.name))),
    ]
}

pub(crate) fn add(table: &str, what: What, new: &Piece) -> Vec<Step> {
    match what {
        What::Column => {
            let mut steps = sequence(table, new.column(), Phase::Columns);
            steps.insert(steps.len().min(1), Step::new(Phase::Columns, format!("alter table {table} add column {} {}", ident(&new.name), new.definition)));
            steps
        }
        What::Index => vec![Step::new(Phase::AddRules, new.definition.clone())],
        _ => {
            let phase = if what == What::ForeignKey { Phase::AddForeignKeys } else { Phase::AddRules };
            vec![Step::new(phase, format!("alter table {table} add constraint {} {}", ident(&new.name), new.definition))]
        }
    }
}

pub(crate) fn drop(table: &str, what: What, old: &Piece) -> Vec<Step> {
    let name = ident(&old.name);
    vec![match what {
        What::Column => Step::new(Phase::Columns, format!("alter table {table} drop column {name}")),
        What::Index => {
            // An index is in its table's schema. A quote in a name is doubled, so
            // the first one alone before a dot ends the schema.
            let schema = &table[..table.find("\".\"").expect("the table is named with its schema") + 1];
            Step::new(Phase::DropRules, format!("drop index {schema}.{name}"))
        }
        What::ForeignKey => Step::new(Phase::DropForeignKeys, format!("alter table {table} drop constraint {name}")),
        _ => Step::new(Phase::DropRules, format!("alter table {table} drop constraint {name}")),
    }]
}

pub(crate) fn change_column(table: &str, old: &Column, new: &Piece) -> Vec<Step> {
    let to = new.column();
    let name = ident(&new.name);
    let retyped = old.data_type != to.data_type;
    // An expression can't be changed before Postgres 17, nor given to a column.
    if is_computed(to) && (retyped || old.default != to.default) {
        let mut steps = drop(table, What::Column, new);
        steps.extend(add(table, What::Column, new));
        return steps;
    }
    let is_identity = |c: &Column| c.default.as_deref().is_some_and(|d| d.ends_with("as identity"));
    let plain = |c: &Column| c.default.clone().filter(|_| !is_identity(c) && !is_computed(c));
    let mut out = vec![];
    if is_computed(old) && !is_computed(to) {
        out.push("drop expression".to_string());
    }
    if is_identity(old) && !is_identity(to) {
        out.push("drop identity".into());
    }
    // The default may not convert along with the type, so it goes first.
    let (had, has) = (plain(old), plain(to));
    if had.is_some() && (retyped || had != has) && (retyped || has.is_none()) {
        out.push("drop default".into());
    }
    if retyped {
        out.push(format!("type {} using {name}::{}", to.data_type, to.data_type));
    }
    if let Some(default) = has.filter(|has| retyped || had.as_ref() != Some(has)) {
        out.push(format!("set default {default}"));
    }
    // An identity column has to be not null already.
    if old.nullable != to.nullable {
        out.push(if to.nullable { "drop not null" } else { "set not null" }.into());
    }
    match (is_identity(old), &to.default) {
        (false, Some(identity)) if is_identity(to) => out.push(format!("add {identity}")),
        (true, Some(identity)) if is_identity(to) && old.default != to.default => out.push(format!("set {}", identity.trim_end_matches(" as identity"))),
        _ => {}
    }
    let mut steps = if old.default == to.default { vec![] } else { sequence(table, to, Phase::Columns) };
    let at = steps.len().min(1);
    steps.splice(at..at, out.into_iter().map(|what| Step::new(Phase::Columns, format!("alter table {table} alter column {name} {what}"))));
    steps
}
