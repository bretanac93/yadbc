//! SQLite's part of [`crate::migrate`]. It keeps each table as the statement that
//! made it, so its pieces are read from there. It can add and drop columns; any
//! other change to a table means making it again, which is left to a person.

use crate::Dialect;
use crate::migrate::{Parts, Phase, Piece, Step, What};
use crate::structure::Structure;

pub(crate) fn parts(s: &Structure) -> Parts {
    let sql = without_comments(&s.create);
    let (body, options) = body(&sql);
    let mut parts = Parts { options: normal(options), ..Parts::default() };
    for piece in body {
        let (name, rest) = split_name(piece);
        let is_rule = !piece.starts_with(['"', '`', '[', '\'']) && ["constraint", "primary", "unique", "check", "foreign"].iter().any(|w| name.eq_ignore_ascii_case(w));
        if is_rule {
            parts.constraints.push(Piece { same_as: normal(piece), ..Piece::new(normal(piece), normal(piece)) });
        } else {
            let column = s.columns.iter().find(|c| c.name == name).cloned().unwrap_or_default();
            parts.columns.push(Piece { same_as: normal(rest), column: Some(column), ..Piece::new(name, rest) });
        }
    }
    parts.indexes = s.indexes.iter().filter(|i| !i.definition.starts_with("--")).map(|i| Piece { same_as: normal(&i.definition), ..Piece::new(&i.name, &i.definition) }).collect();
    parts
}

pub(crate) fn create(s: &Structure, parts: &Parts) -> Vec<Step> {
    let mut steps = vec![Step::new(Phase::CreateTables, s.create.clone())];
    steps.extend(parts.indexes.iter().map(|i| Step::new(Phase::AddRules, i.definition.clone())));
    steps
}

const BY_HAND: &str = "SQLite can't change a table's constraints in place. Recreate the table by hand.";

pub(crate) fn add(table: &str, what: What, new: &Piece) -> Result<Vec<Step>, String> {
    match what {
        What::Column if ["primary key", "unique"].iter().any(|rule| new.same_as.contains(rule)) => Err("SQLite can't add a primary key or unique column. Recreate the table by hand.".into()),
        What::Column => Ok(vec![Step::new(Phase::Columns, format!("alter table {table} add column {} {}", Dialect::SQLITE.ident(&new.name), new.definition).trim_end())]),
        What::Index => Ok(vec![Step::new(Phase::AddRules, new.definition.clone())]),
        _ => Err(BY_HAND.into()),
    }
}

pub(crate) fn drop(table: &str, what: What, old: &Piece) -> Result<Vec<Step>, String> {
    let name = Dialect::SQLITE.ident(&old.name);
    match what {
        What::Column => Ok(vec![Step::new(Phase::Columns, format!("alter table {table} drop column {name}"))]),
        What::Index => Ok(vec![Step::new(Phase::DropRules, format!("drop index {}.{name}", Dialect::SQLITE.ident("main")))]),
        _ => Err(BY_HAND.into()),
    }
}

/// The quote that ends text or a name begun with `open`.
fn closing(open: char) -> Option<char> {
    match open {
        '\'' | '"' | '`' => Some(open),
        '[' => Some(']'),
        _ => None,
    }
}

/// `sql` with each comment as a space, but not in quotes.
fn without_comments(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut quote = None;
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        let comment = match quote {
            Some(_) => None,
            None if rest.starts_with("--") => Some(rest.find('\n').unwrap_or(rest.len())),
            None if rest.starts_with("/*") => Some(rest.find("*/").map_or(rest.len(), |i| i + 2)),
            None => None,
        };
        if let Some(len) = comment {
            out.push(' ');
            rest = &rest[len..];
            continue;
        }
        quote = if quote == Some(c) { None } else { quote.or_else(|| closing(c)) };
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// What's between a `create table`'s parentheses, split at its commas, and what follows.
fn body(sql: &str) -> (Vec<&str>, &str) {
    let (mut pieces, mut depth, mut quote, mut from) = (vec![], 0, None, 0);
    for (i, c) in sql.char_indices() {
        if quote.is_some() {
            quote = quote.filter(|q| *q != c);
            continue;
        }
        quote = closing(c);
        match c {
            '(' => {
                depth += 1;
                if depth == 1 {
                    from = i + 1;
                }
            }
            ',' if depth == 1 => {
                pieces.push(sql[from..i].trim());
                from = i + 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    pieces.push(sql[from..i].trim());
                    return (pieces, sql[i + 1..].trim());
                }
            }
            _ => {}
        }
    }
    (pieces, "")
}

/// A piece's first name, without its quotes, and the rest.
fn split_name(piece: &str) -> (String, &str) {
    let Some(open) = piece.chars().next() else { return Default::default() };
    let Some(close) = closing(open) else {
        let end = piece.find(|c: char| c.is_whitespace() || c == '(').unwrap_or(piece.len());
        return (piece[..end].into(), piece[end..].trim());
    };
    let mut name = String::new();
    let mut chars = piece.char_indices().skip(1).peekable();
    while let Some((i, c)) = chars.next() {
        if c == close {
            // Doubled, it's one in the name.
            if close == ']' || chars.next_if(|(_, next)| *next == close).is_none() {
                return (name, piece[i + c.len_utf8()..].trim());
            }
        }
        name.push(c);
    }
    (name, "")
}

/// `sql` in one spelling: lower case, one space where any were and none beside
/// punctuation, names without quotes. Text keeps its case.
fn normal(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let (mut quote, mut space) = (None, false);
    for c in sql.chars() {
        if quote == Some(c) {
            quote = None;
            if c == '\'' {
                out.push(c);
            }
            continue;
        }
        if quote.is_some() {
            out.push(c);
            continue;
        }
        if c.is_whitespace() {
            space = true;
            continue;
        }
        let tight = |c: char| "(),=<>+-*/|".contains(c);
        if std::mem::take(&mut space) && !tight(c) && out.chars().last().is_some_and(|last| !tight(last)) {
            out.push(' ');
        }
        quote = closing(c);
        match quote {
            Some('\'') => out.push(c),
            Some(_) => {}
            None => out.extend(c.to_lowercase()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pieces_from_the_statement() {
        let create = "CREATE TABLE \"a(b\" ( id INTEGER PRIMARY KEY, -- the key, (really)\n [odd, name] text DEFAULT 'a,''(b' /* , */ CHECK (length(\"odd, name\") > 1),\n plain, constraint x UNIQUE (id, plain), foreign key (plain) references o ) WITHOUT ROWID, STRICT";
        let p = parts(&Structure { create: create.into(), ..Structure::default() });
        let columns: Vec<_> = p.columns.iter().map(|c| (c.name.as_str(), c.same_as.as_str())).collect();
        assert_eq!(columns, [("id", "integer primary key"), ("odd, name", "text default 'a,''(b' check(length(odd, name)>1)"), ("plain", "")]);
        assert_eq!(p.constraints.iter().map(|c| c.definition.as_str()).collect::<Vec<_>>(), ["constraint x unique(id,plain)", "foreign key(plain)references o"]);
        assert_eq!(p.options, "without rowid,strict");
    }

    #[test]
    fn layout_isnt_a_difference_but_text_is() {
        assert_eq!(normal("TEXT  not null\nDEFAULT ( 1 )"), normal("text NOT NULL default(1)"));
        assert_eq!(normal("`a` > \"b\""), "a>b");
        assert_ne!(normal("default 'A'"), normal("default 'a'"));
    }
}
