//! MySQL's part of [`crate::migrate`]: a table's pieces are the lines of the
//! server's own `show create table`, one for each.

use crate::Dialect;
use crate::migrate::{Parts, Phase, Piece, Step, What};
use crate::structure::Structure;

pub(crate) fn parts(s: &Structure) -> Parts {
    let mut parts = Parts::default();
    let mut lines = s.create.lines().skip(1);
    for line in lines.by_ref() {
        if let Some(options) = line.strip_prefix(')') {
            parts.options = without_counter(options);
            break;
        }
        let line = line.trim().trim_end_matches(',');
        let name = first_name(line);
        let piece = Piece::new(name.clone().unwrap_or_else(|| "PRIMARY".into()), line);
        if line.starts_with('`') {
            let name = name.unwrap_or_default();
            let definition = line[Dialect::MYSQL.ident(&name).len()..].trim();
            let column = s.columns.iter().find(|c| c.name == name).cloned();
            parts.columns.push(Piece { column: column.or_else(|| Some(Default::default())), ..Piece::new(name, definition) });
        } else if line.starts_with("PRIMARY KEY") || line.contains("` CHECK (") {
            parts.constraints.push(piece);
        } else if line.starts_with("CONSTRAINT ") {
            parts.foreign_keys.push(piece);
        } else {
            parts.indexes.push(piece);
        }
    }
    // Partitions are on the lines after.
    for line in lines {
        parts.options += &format!("\n{line}");
    }
    parts
}

/// The first quoted name in `line`; none in a primary key's before its columns.
fn first_name(line: &str) -> Option<String> {
    let from = line.find('`')?;
    if line[..from].contains('(') {
        return None;
    }
    let mut name = String::new();
    let mut rest = line[from + 1..].chars().peekable();
    while let Some(c) = rest.next() {
        if c == '`' && rest.next_if_eq(&'`').is_none() {
            break;
        }
        name.push(c);
    }
    Some(name)
}

/// Table options less where auto_increment has got to, which is data.
fn without_counter(options: &str) -> String {
    let words = options.trim().split(' ').filter(|w| w.strip_prefix("AUTO_INCREMENT=").is_none_or(|n| n.parse::<u64>().is_err()));
    words.collect::<Vec<_>>().join(" ")
}

pub(crate) fn create(table: &str, parts: &Parts) -> Vec<Step> {
    let columns = parts.columns.iter().map(|c| format!("    {} {}", Dialect::MYSQL.ident(&c.name), c.definition));
    let rules = parts.constraints.iter().chain(&parts.indexes).map(|p| format!("    {}", p.definition));
    let body: Vec<String> = columns.chain(rules).collect();
    let mut steps = vec![Step::new(Phase::CreateTables, format!("create table {table} (\n{}\n) {}", body.join(",\n"), parts.options))];
    steps.extend(parts.foreign_keys.iter().flat_map(|k| add(table, What::ForeignKey, k)));
    steps
}

/// A clause of the table's one `alter table`.
fn clause(table: &str, sql: String) -> Vec<Step> {
    vec![Step { phase: Phase::Columns, sql, clause_of: Some(table.into()) }]
}

pub(crate) fn add(table: &str, what: What, new: &Piece) -> Vec<Step> {
    match what {
        What::Column => clause(table, format!("add column {} {}", Dialect::MYSQL.ident(&new.name), new.definition)),
        // Apart, since a key can't be dropped and added again in one statement.
        What::ForeignKey => vec![Step::new(Phase::AddForeignKeys, format!("alter table {table} add {}", new.definition))],
        _ => clause(table, format!("add {}", new.definition)),
    }
}

pub(crate) fn drop(table: &str, what: What, old: &Piece) -> Vec<Step> {
    let name = Dialect::MYSQL.ident(&old.name);
    match what {
        What::Column => clause(table, format!("drop column {name}")),
        What::ForeignKey => vec![Step::new(Phase::DropForeignKeys, format!("alter table {table} drop foreign key {name}"))],
        What::Constraint if old.definition.starts_with("PRIMARY KEY") => clause(table, "drop primary key".into()),
        What::Constraint => clause(table, format!("drop check {name}")),
        _ => clause(table, format!("drop index {name}")),
    }
}

pub(crate) fn change_column(table: &str, new: &Piece) -> Vec<Step> {
    clause(table, format!("modify column {} {}", Dialect::MYSQL.ident(&new.name), new.definition))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_servers_own_lines() {
        let create = "CREATE TABLE `s`.`t` (\n  `a``b` int NOT NULL AUTO_INCREMENT,\n  `note` text COMMENT 'x, (y)',\n  PRIMARY KEY (`a``b`),\n  UNIQUE KEY `u` (`note`(10)),\n  CONSTRAINT `fk` FOREIGN KEY (`x`) REFERENCES `o` (`id`),\n  CONSTRAINT `ck` CHECK ((`x` > 0))\n) ENGINE=InnoDB AUTO_INCREMENT=42 DEFAULT CHARSET=utf8mb4";
        let p = parts(&Structure { create: create.into(), ..Structure::default() });
        let names = |pieces: &[Piece]| pieces.iter().map(|p| (p.name.clone(), p.definition.clone())).collect::<Vec<_>>();
        assert_eq!(names(&p.columns), [("a`b".into(), "int NOT NULL AUTO_INCREMENT".into()), ("note".into(), "text COMMENT 'x, (y)'".into())]);
        assert_eq!(names(&p.constraints), [("PRIMARY".into(), "PRIMARY KEY (`a``b`)".into()), ("ck".into(), "CONSTRAINT `ck` CHECK ((`x` > 0))".into())]);
        assert_eq!((p.foreign_keys[0].name.as_str(), p.indexes[0].name.as_str()), ("fk", "u"));
        assert_eq!(p.options, "ENGINE=InnoDB DEFAULT CHARSET=utf8mb4");
    }
}
